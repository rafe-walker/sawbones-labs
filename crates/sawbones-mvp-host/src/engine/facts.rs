//! [`MemoryFacts`]: [`SawFacts`] kept in memory, for the tests and for a
//! host that has no instruments of its own to ask (the simulated bench).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

use super::domain::SawFacts;
use crate::journal::Principal as SawPrincipal;
use crate::plan::LatchStamp;

#[derive(Debug, Default)]
struct Inner {
    latches: BTreeMap<String, LatchStamp>,
    instruments: BTreeSet<String>,
    handles: BTreeMap<(String, String), String>,
    unknown: BTreeSet<String>,
}

/// Facts the caller sets by hand. A principal's latch starts tripped by the
/// host's start, as [`crate::latch::HostLatch`] does.
#[derive(Debug, Default)]
pub struct MemoryFacts {
    inner: Mutex<Inner>,
}

const START: LatchStamp = LatchStamp {
    clear: false,
    by: "host_start",
    turn: 0,
};

impl MemoryFacts {
    /// No instruments, no handles, every latch tripped by the host's start.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Enrols an instrument.
    pub fn enrol(&self, id: &str) {
        self.lock().instruments.insert(id.to_owned());
    }

    /// Gives `who` a stored reading `handle` at `version`.
    pub fn set_handle(&self, who: &str, handle: &str, version: &str) {
        self.lock()
            .handles
            .insert((who.to_owned(), handle.to_owned()), version.to_owned());
    }

    /// Marks `target` as having an intent of unknown outcome.
    pub fn set_unknown(&self, target: &str) {
        self.lock().unknown.insert(target.to_owned());
    }

    /// Trips `who`'s latch with outside content from `by`, in the next turn.
    pub fn taint(&self, who: &str, by: &'static str) {
        let mut g = self.lock();
        let now = g.latches.get(who).copied().unwrap_or(START);
        g.latches.insert(
            who.to_owned(),
            LatchStamp {
                clear: false,
                by,
                turn: now.turn + 1,
            },
        );
    }

    /// Clears `who`'s latch.
    pub fn clear(&self, who: &str) {
        let mut g = self.lock();
        let turn = g.latches.get(who).map_or(0, |l| l.turn);
        g.latches.insert(
            who.to_owned(),
            LatchStamp {
                clear: true,
                by: "none",
                turn,
            },
        );
    }
}

impl SawFacts for MemoryFacts {
    fn latch_stamp(&self, who: &SawPrincipal) -> LatchStamp {
        self.lock()
            .latches
            .get(who.as_str())
            .copied()
            .unwrap_or(START)
    }

    fn instrument_enrolled(&self, id: &str) -> bool {
        self.lock().instruments.contains(id)
    }

    fn handle_version(&self, who: &SawPrincipal, handle: &str) -> Option<String> {
        self.lock()
            .handles
            .get(&(who.as_str().to_owned(), handle.to_owned()))
            .cloned()
    }

    fn outcome_unknown(&self, target: &str) -> bool {
        self.lock().unknown.contains(target)
    }
}
