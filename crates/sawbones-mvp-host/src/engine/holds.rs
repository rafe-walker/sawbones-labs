//! The S.A.W.'s holds, kept in the engine's hold store (switch stage 6, #538).
//!
//! `hold.acquire` and `hold.release` used to run on a table of the S.A.W.'s
//! own. They now take and give back holds of [`mws_engine::hold::MemoryHolds`],
//! the store the engine is built with, so the engine's own hold check at
//! commit and its fence generations protect the S.A.W.'s targets.
//!
//! The engine owns its store, and the domain's `apply` has no way to reach
//! it, so the store sits behind a lock that the engine and the domain share
//! ([`SawHolds`] is a handle; a clone is the same store). The engine runs one
//! call at a time, so the lock never waits.
//!
//! What the S.A.W. keeps of its own, and how the store expresses it:
//!
//! - no time to live: the longest hold is `u64::MAX` ms and every hold is
//!   taken for that long, so the expiry saturates and nothing lapses;
//! - at most [`MAX_HOLDS`] holds in all (`store_full`): the store's total cap;
//!   a principal may hold as many as there are;
//! - the id `hd-N`, never reused: the store's own ids, in the same format,
//!   counted the same way (a renewal and a refusal take no number).

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use mws_engine::config::EngineConfig;
use mws_engine::hold::{Fence, Hold, HoldRefusal, HoldStore, MemoryHolds};
use mws_engine::principal::Principal as EnginePrincipal;

use super::check::HoldInfo;
use super::lane::{Landed, Undo};
use crate::journal::Principal;

/// The most holds the daemon keeps at once.
pub const MAX_HOLDS: usize = 256;

/// How long a hold is taken for: for ever (the store's expiry saturates).
const NO_TTL_MS: u64 = u64::MAX;

/// The S.A.W.'s holds: a handle on the engine's hold store.
#[derive(Clone)]
pub struct SawHolds {
    store: Arc<Mutex<MemoryHolds>>,
}

impl std::fmt::Debug for SawHolds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SawHolds")
            .field("holds", &self.list().len())
            .finish()
    }
}

/// A store hold as the S.A.W. knows it. `None` for a holder whose name is not
/// a S.A.W. principal (the S.A.W. never takes a hold for one).
fn info(h: &Hold) -> Option<HoldInfo> {
    Some(HoldInfo {
        id: h.id.clone(),
        instrument: h.target.clone(),
        principal: Principal::new(&h.holder.agent).ok()?,
    })
}

/// The number in `hd-N`, to put the holds in the order they were taken.
fn number(id: &str) -> u64 {
    id.strip_prefix("hd-")
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

impl SawHolds {
    /// An empty store under `config`'s hold limits and the S.A.W.'s total.
    #[must_use]
    pub fn new(config: &EngineConfig) -> Self {
        Self {
            store: Arc::new(Mutex::new(
                MemoryHolds::from_config(config).with_max_total(MAX_HOLDS),
            )),
        }
    }

    fn lock(&self) -> MutexGuard<'_, MemoryHolds> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Nothing lapses, so any time answers the same.
    fn every(&self) -> Vec<Hold> {
        self.lock().list(0).unwrap_or_default()
    }

    /// The hold on an instrument, if any.
    #[must_use]
    pub fn on(&self, instrument: &str) -> Option<HoldInfo> {
        self.lock().on(instrument, 0).as_ref().and_then(info)
    }

    /// The hold with id `hd-N`.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<HoldInfo> {
        self.every().iter().find(|h| h.id == id).and_then(info)
    }

    /// Every hold, oldest first.
    #[must_use]
    pub fn list(&self) -> Vec<HoldInfo> {
        let mut all = self.every();
        all.sort_by_key(|h| number(&h.id));
        all.iter().filter_map(info).collect()
    }

    /// The fence of `who`'s own hold on `target`, if `who` holds it.
    #[must_use]
    pub fn fence_of(&self, who: &EnginePrincipal, target: &str) -> Option<Fence> {
        self.lock()
            .on(target, 0)
            .filter(|h| h.holder.plan_scope() == who.plan_scope())
            .map(|h| h.fence)
    }

    /// `hold.acquire`: takes `instrument` for `who`. Holding it already is
    /// not a new hold (the same id, nothing to undo).
    pub(crate) fn run_acquire(
        &self,
        who: &EnginePrincipal,
        instrument: &str,
        now_ms: u64,
    ) -> Result<Landed, &'static str> {
        let mut store = self.lock();
        match store.on(instrument, now_ms) {
            Some(h) if h.holder.plan_scope() == who.plan_scope() => Ok(Landed {
                id: Some(h.id),
                undo: Undo::None,
                notice: None,
            }),
            Some(_) => Err("held"),
            None => match store.acquire(who, instrument, NO_TTL_MS, now_ms) {
                Ok(h) => Ok(Landed {
                    undo: Undo::ReleaseHold(h.id.clone()),
                    notice: None,
                    id: Some(h.id),
                }),
                Err(HoldRefusal::Locked { .. }) => Err("held"),
                Err(_) => Err("store_full"),
            },
        }
    }

    /// `hold.release`: gives back hold `id` of `who`'s. The hold is returned
    /// too, for the put-back.
    pub(crate) fn run_release(
        &self,
        who: &EnginePrincipal,
        id: &str,
        now_ms: u64,
    ) -> Result<(Landed, Hold), &'static str> {
        let mut store = self.lock();
        let hold = store
            .list(now_ms)
            .unwrap_or_default()
            .into_iter()
            .find(|h| h.id == id)
            .ok_or("no_such_hold")?;
        if hold.holder.plan_scope() != who.plan_scope() {
            return Err("not_permitted");
        }
        store.release(who, id, now_ms).map_err(|_| "no_such_hold")?;
        let info = info(&hold).ok_or("no_such_hold")?;
        Ok((
            Landed {
                id: Some(hold.id.clone()),
                undo: Undo::RestoreHold(info),
                notice: None,
            },
            hold,
        ))
    }

    /// The undo of an acquire: gives the hold back.
    pub(crate) fn undo_acquire(&self, who: &EnginePrincipal, id: &str, now_ms: u64) {
        let _ = self.lock().release(who, id, now_ms);
    }

    /// The undo of a release: puts the hold back as it was.
    pub(crate) fn undo_release(&self, hold: &Hold, now_ms: u64) {
        let _ = self.lock().restore(hold, now_ms);
    }
}

/// The engine's own view of the store: every call is the store's.
impl HoldStore for SawHolds {
    fn acquire(
        &mut self,
        who: &EnginePrincipal,
        target: &str,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<Hold, HoldRefusal> {
        self.lock().acquire(who, target, ttl_ms, now_ms)
    }

    fn release(
        &mut self,
        who: &EnginePrincipal,
        hold_id: &str,
        now_ms: u64,
    ) -> Result<(), HoldRefusal> {
        self.lock().release(who, hold_id, now_ms)
    }

    fn on(&self, target: &str, now_ms: u64) -> Option<Hold> {
        self.lock().on(target, now_ms)
    }

    fn list(&self, now_ms: u64) -> Result<Vec<Hold>, HoldRefusal> {
        self.lock().list(now_ms)
    }

    fn check(
        &self,
        who: &EnginePrincipal,
        target: &str,
        fence: Option<Fence>,
        now_ms: u64,
    ) -> Result<(), HoldRefusal> {
        self.lock().check(who, target, fence, now_ms)
    }

    fn restore(&mut self, hold: &Hold, now_ms: u64) -> Result<(), HoldRefusal> {
        self.lock().restore(hold, now_ms)
    }
}
