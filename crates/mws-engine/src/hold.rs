//! Holds with a fence (#538).
//!
//! `hold.acquire` takes a target for a while and returns a [`Fence`]: a
//! per-target generation that rises with every acquire and never repeats.
//! A commit under a hold presents the fence; a stale fence (the hold expired
//! and someone else took the target) is refused as `locked` with `held_by`.
//! Reads are never blocked, and a hold never blocks a step that only
//! tightens. Holds and fences live behind [`HoldStore`]; [`MemoryHolds`] is
//! the default and does not survive a restart.

use crate::principal::Principal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A per-target hold generation. Never repeats for a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Fence(pub u64);

/// A hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hold {
    /// The hold's id.
    pub id: String,
    /// What is held.
    pub target: String,
    /// Who holds it (scope: agent and session). `holder.assurance` is only
    /// reliable on the value [`HoldStore::acquire`] returned: a persistent
    /// store may not keep it, so the engine never decides anything on a
    /// stored hold's assurance.
    pub holder: Principal,
    /// Its fence.
    pub fence: Fence,
    /// When it lapses, in host milliseconds.
    pub expires_ms: u64,
}

/// Why a hold call was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum HoldRefusal {
    /// Another principal holds the target, or the caller's own hold lapsed
    /// (`locked`).
    Locked {
        /// The holder's agent name, or `None` when nobody holds it now (the
        /// caller presented a fence from a lapsed hold).
        held_by: Option<String>,
    },
    /// The principal already holds as many as allowed.
    TooMany,
    /// The time to live is zero or over the host's limit.
    BadTtl,
    /// No such hold, or not the caller's.
    NoSuchHold,
    /// The target does not exist or cannot be held.
    NoSuchTarget,
    /// The hold store could not be read or written.
    Unavailable(String),
}

/// Where holds live.
///
/// A store may share its storage with locks of its own that are not engine
/// holds (FlynnOS's interim claims). Those may still block an engine write
/// (through [`HoldStore::check`]), but the engine never takes, renews,
/// releases or lists them: any future listing of holds returns engine holds
/// only.
pub trait HoldStore {
    /// Takes `target` for `ttl_ms`, or renews the caller's own hold on it
    /// (same fence).
    fn acquire(
        &mut self,
        who: &Principal,
        target: &str,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<Hold, HoldRefusal>;

    /// Gives a hold back.
    fn release(&mut self, who: &Principal, hold_id: &str, now_ms: u64) -> Result<(), HoldRefusal>;

    /// The live hold on `target`, if any.
    fn on(&self, target: &str, now_ms: u64) -> Option<Hold>;

    /// Puts back a hold this store released a moment ago, under its own id,
    /// fence and expiry: the undo of a release, for a host that rolls a batch
    /// back. Fences never go back: the store's generation counters are not
    /// touched, so the next acquire still gets a higher fence. Limits are not
    /// checked, as the hold was there before. The default refuses with
    /// [`HoldRefusal::Unavailable`], for a store that cannot do it.
    ///
    /// # Errors
    ///
    /// [`HoldRefusal::Locked`] if `hold.target` is held now (by anyone), and
    /// [`HoldRefusal::Unavailable`] if the store cannot put a hold back.
    fn restore(&mut self, hold: &Hold, now_ms: u64) -> Result<(), HoldRefusal> {
        let _ = (hold, now_ms);
        Err(HoldRefusal::Unavailable(
            "this hold store cannot put a hold back".into(),
        ))
    }

    /// Every live engine hold, in any order. The default refuses with
    /// [`HoldRefusal::Unavailable`], for a store that cannot enumerate; a
    /// store that shares storage with locks of its own lists engine holds
    /// only.
    ///
    /// # Errors
    ///
    /// [`HoldRefusal::Unavailable`] if the store cannot be listed or read.
    fn list(&self, now_ms: u64) -> Result<Vec<Hold>, HoldRefusal> {
        let _ = now_ms;
        Err(HoldRefusal::Unavailable(
            "this hold store cannot list holds".into(),
        ))
    }

    /// Whether `who` may write `target` now, presenting `fence`. A target
    /// nobody holds needs no fence; a held target needs the holder's
    /// principal (agent and session) and its current fence.
    fn check(
        &self,
        who: &Principal,
        target: &str,
        fence: Option<Fence>,
        now_ms: u64,
    ) -> Result<(), HoldRefusal> {
        match self.on(target, now_ms) {
            None => match fence {
                // The caller thinks it holds the target but its hold lapsed.
                Some(_) => Err(HoldRefusal::Locked { held_by: None }),
                None => Ok(()),
            },
            Some(h) if h.holder.plan_scope() == who.plan_scope() && fence == Some(h.fence) => {
                Ok(())
            }
            Some(h) => Err(HoldRefusal::Locked {
                held_by: Some(h.holder.agent),
            }),
        }
    }
}

/// Holds in memory, lost at restart.
///
/// It keeps one generation counter per target ever held, so fences never
/// repeat while the process lives. A persistent store must keep its
/// generations too (or derive them from something that never goes back,
/// such as a ledger counter), or a fence could repeat after a restart.
#[derive(Debug, Clone)]
pub struct MemoryHolds {
    max_ttl_ms: u64,
    max_per_principal: usize,
    max_total: Option<usize>,
    next_id: u64,
    generations: BTreeMap<String, u64>,
    holds: BTreeMap<String, Hold>,
}

impl MemoryHolds {
    /// A store with the host's limits.
    #[must_use]
    pub fn new(max_ttl_ms: u64, max_per_principal: usize) -> Self {
        Self {
            max_ttl_ms,
            max_per_principal,
            max_total: None,
            next_id: 0,
            generations: BTreeMap::new(),
            holds: BTreeMap::new(),
        }
    }

    /// A store with the limits in `config`.
    #[must_use]
    pub fn from_config(config: &crate::config::EngineConfig) -> Self {
        Self::new(config.hold_max_ttl_ms, config.max_holds_per_principal)
    }

    /// Also caps the live holds across every principal (default: no cap).
    /// A host that wants "no time to live" sets `hold_max_ttl_ms` to
    /// `u64::MAX` and acquires with `ttl_ms` of `u64::MAX`: the expiry
    /// saturates, so the hold lasts until it is released.
    #[must_use]
    pub fn with_max_total(mut self, max_total: usize) -> Self {
        self.max_total = Some(max_total);
        self
    }

    fn live(&self, now_ms: u64) -> impl Iterator<Item = &Hold> {
        self.holds.values().filter(move |h| h.expires_ms > now_ms)
    }
}

impl HoldStore for MemoryHolds {
    fn acquire(
        &mut self,
        who: &Principal,
        target: &str,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<Hold, HoldRefusal> {
        if ttl_ms == 0 || ttl_ms > self.max_ttl_ms {
            return Err(HoldRefusal::BadTtl);
        }
        let expires_ms = now_ms.saturating_add(ttl_ms);
        if let Some(h) = self.on(target, now_ms) {
            if h.holder.plan_scope() != who.plan_scope() {
                return Err(HoldRefusal::Locked {
                    held_by: Some(h.holder.agent),
                });
            }
            let renewed = Hold { expires_ms, ..h };
            self.holds.insert(target.to_owned(), renewed.clone());
            return Ok(renewed);
        }
        let mine = self
            .live(now_ms)
            .filter(|h| h.holder.plan_scope() == who.plan_scope())
            .count();
        if mine >= self.max_per_principal {
            return Err(HoldRefusal::TooMany);
        }
        if self
            .max_total
            .is_some_and(|max| self.live(now_ms).count() >= max)
        {
            return Err(HoldRefusal::TooMany);
        }
        let gen = self.generations.entry(target.to_owned()).or_insert(0);
        *gen += 1;
        self.next_id += 1;
        let hold = Hold {
            id: format!("hd-{}", self.next_id),
            target: target.to_owned(),
            holder: who.clone(),
            fence: Fence(*gen),
            expires_ms,
        };
        self.holds.insert(target.to_owned(), hold.clone());
        Ok(hold)
    }

    fn release(&mut self, who: &Principal, hold_id: &str, now_ms: u64) -> Result<(), HoldRefusal> {
        let target = self
            .live(now_ms)
            .find(|h| h.id == hold_id && h.holder.plan_scope() == who.plan_scope())
            .map(|h| h.target.clone())
            .ok_or(HoldRefusal::NoSuchHold)?;
        self.holds.remove(&target);
        Ok(())
    }

    fn on(&self, target: &str, now_ms: u64) -> Option<Hold> {
        self.holds
            .get(target)
            .filter(|h| h.expires_ms > now_ms)
            .cloned()
    }

    fn list(&self, now_ms: u64) -> Result<Vec<Hold>, HoldRefusal> {
        Ok(self.live(now_ms).cloned().collect())
    }

    fn restore(&mut self, hold: &Hold, now_ms: u64) -> Result<(), HoldRefusal> {
        if let Some(h) = self.on(&hold.target, now_ms) {
            return Err(HoldRefusal::Locked {
                held_by: Some(h.holder.agent),
            });
        }
        self.holds.insert(hold.target.clone(), hold.clone());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::principal::Assurance;

    fn p(agent: &str, session: &str) -> Principal {
        Principal {
            agent: agent.into(),
            session: session.into(),
            assurance: Assurance::SelfAsserted,
        }
    }

    #[test]
    fn an_expired_holder_cannot_write_after_another_takes_the_target() {
        let mut s = MemoryHolds::new(900_000, 4);
        let a = p("a", "1");
        let b = p("b", "1");
        let ha = s.acquire(&a, "T-1", 1_000, 0).unwrap();
        assert_eq!(
            s.acquire(&b, "T-1", 1_000, 10),
            Err(HoldRefusal::Locked {
                held_by: Some("a".into())
            })
        );
        let hb = s.acquire(&b, "T-1", 1_000, 2_000).unwrap();
        assert!(hb.fence > ha.fence);
        assert!(s.check(&a, "T-1", Some(ha.fence), 2_001).is_err());
        assert!(s.check(&b, "T-1", Some(hb.fence), 2_001).is_ok());
        // The lease lapsed and nobody took it: the stale fence is still refused.
        assert!(s.check(&b, "T-1", Some(hb.fence), 9_999).is_err());
        assert!(s.check(&b, "T-1", None, 9_999).is_ok());
    }

    #[test]
    fn fences_never_repeat_after_release() {
        let mut s = MemoryHolds::new(900_000, 4);
        let a = p("a", "1");
        let h1 = s.acquire(&a, "T-1", 1_000, 0).unwrap();
        s.release(&a, &h1.id, 1).unwrap();
        let h2 = s.acquire(&a, "T-1", 1_000, 2).unwrap();
        assert!(h2.fence > h1.fence);
    }

    #[test]
    fn limits() {
        let mut s = MemoryHolds::new(900_000, 1);
        let a = p("a", "1");
        assert_eq!(s.acquire(&a, "T-1", 0, 0), Err(HoldRefusal::BadTtl));
        assert_eq!(s.acquire(&a, "T-1", 900_001, 0), Err(HoldRefusal::BadTtl));
        s.acquire(&a, "T-1", 1_000, 0).unwrap();
        assert_eq!(s.acquire(&a, "T-2", 1_000, 0), Err(HoldRefusal::TooMany));
    }

    #[test]
    fn a_total_cap_counts_every_principal_and_no_ttl_never_lapses() {
        let mut s = MemoryHolds::new(u64::MAX, 10).with_max_total(2);
        let (a, b) = (p("a", "1"), p("b", "1"));
        let h1 = s.acquire(&a, "T-1", u64::MAX, 0).unwrap();
        s.acquire(&b, "T-2", u64::MAX, 0).unwrap();
        assert_eq!(s.acquire(&a, "T-3", u64::MAX, 0), Err(HoldRefusal::TooMany));
        // Renewing one's own hold is not a new hold.
        assert_eq!(s.acquire(&a, "T-1", u64::MAX, 5).unwrap().id, h1.id);
        // Nothing lapses, however late it is.
        assert!(s.on("T-1", u64::MAX - 1).is_some());
        assert_eq!(s.list(u64::MAX - 1).unwrap().len(), 2);
        // A release makes room.
        s.release(&a, &h1.id, 6).unwrap();
        assert!(s.acquire(&a, "T-3", u64::MAX, 7).is_ok());
    }

    #[test]
    fn restore_puts_a_released_hold_back_with_its_id_and_fence() {
        let mut s = MemoryHolds::new(900_000, 4);
        let (a, b) = (p("a", "1"), p("b", "1"));
        let h = s.acquire(&a, "T-1", 1_000, 0).unwrap();
        s.release(&a, &h.id, 1).unwrap();
        assert!(s.on("T-1", 2).is_none());
        s.restore(&h, 2).unwrap();
        assert_eq!(s.on("T-1", 3), Some(h.clone()));
        assert!(s.check(&a, "T-1", Some(h.fence), 3).is_ok());
        // Not over a live hold.
        assert_eq!(
            s.restore(&h, 4),
            Err(HoldRefusal::Locked {
                held_by: Some("a".into())
            })
        );
        // The counters did not go back: the next hold on it has a higher fence.
        s.release(&a, &h.id, 5).unwrap();
        let next = s.acquire(&b, "T-1", 1_000, 6).unwrap();
        assert!(next.fence > h.fence);
        assert_ne!(next.id, h.id);
    }

    #[test]
    fn a_store_that_cannot_restore_says_so() {
        struct Bare;
        impl HoldStore for Bare {
            fn acquire(
                &mut self,
                _: &Principal,
                _: &str,
                _: u64,
                _: u64,
            ) -> Result<Hold, HoldRefusal> {
                Err(HoldRefusal::BadTtl)
            }
            fn release(&mut self, _: &Principal, _: &str, _: u64) -> Result<(), HoldRefusal> {
                Err(HoldRefusal::NoSuchHold)
            }
            fn on(&self, _: &str, _: u64) -> Option<Hold> {
                None
            }
        }
        let h = Hold {
            id: "hd-1".into(),
            target: "T-1".into(),
            holder: p("a", "1"),
            fence: Fence(1),
            expires_ms: 9,
        };
        assert!(matches!(
            Bare.restore(&h, 0),
            Err(HoldRefusal::Unavailable(_))
        ));
    }
}
