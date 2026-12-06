//! What the engine path reads of the S.A.W.
//!
//! The engine lives for the whole run and its domain is called without the
//! caller's borrowed state (the latch and store of the connection being
//! served, the host, the reading handles). Each call therefore reads what it
//! needs **first**: [`LiveFacts::load`] asks the call's [`World`] about the
//! principal's latch and about every target, handle, node and capture the
//! request's operations name, and the domain answers from that snapshot.
//!
//! [`MemoryFacts`] is [`SawFacts`] kept in memory, for the tests.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

use sawbones_reading::UtcNanos;
use serde_json::Value;

use super::check::{LatchStamp, OpRequest};
use super::domain::SawFacts;
use crate::capture;
use crate::journal::Principal as SawPrincipal;
use crate::operator::{self, NodeInfo, Seen};

/// What one call reads of the S.A.W., borrowed from the connection being
/// served. It only reads.
pub trait World {
    /// The caller's latch now.
    fn latch_stamp(&self) -> LatchStamp;
    /// Whether an instrument with this id is enrolled.
    fn instrument_enrolled(&self, id: &str) -> bool;
    /// Whether the instrument was detached by a reload.
    fn instrument_detached(&self, id: &str) -> bool;
    /// The content version of a stored set of readings the caller may see.
    fn handle_version(&self, handle: &str) -> Option<String>;
    /// The node `name` for `operator.request`.
    fn node(&self, name: &str) -> Option<NodeInfo>;
    /// One look at `source` now, the baseline a request is judged from.
    fn seen(&self, source: &str) -> Option<Seen>;
    /// Reads `capture.start`'s arguments for instrument `target`.
    ///
    /// # Errors
    ///
    /// The refusal, when the arguments fail.
    fn capture_spec(
        &self,
        target: &str,
        args: &serde_json::Map<String, Value>,
    ) -> Result<capture::Spec, capture::Refusal>;
    /// The host's time.
    fn now(&self) -> UtcNanos;
}

#[derive(Default)]
struct Snap {
    who: String,
    latch: Option<LatchStamp>,
    instruments: BTreeMap<String, (bool, bool)>,
    handles: BTreeMap<String, Option<String>>,
    nodes: BTreeMap<String, Option<NodeInfo>>,
    seen: BTreeMap<String, Option<Seen>>,
    specs: BTreeMap<String, Result<capture::Spec, capture::Refusal>>,
    unknown: BTreeSet<String>,
    now: i64,
}

/// The snapshot of one call's [`World`], the [`SawFacts`] of the live engine.
#[derive(Default)]
pub struct LiveFacts {
    snap: Mutex<Snap>,
}

fn spec_key(target: &str, args: &serde_json::Map<String, Value>) -> String {
    format!("{target}\u{0}{}", Value::Object(args.clone()))
}

impl LiveFacts {
    /// Reads from `world` what the principal `who`'s `ops` need. `unknown` is
    /// the set of targets with an intent that has no outcome.
    pub fn load(&self, world: &dyn World, who: &str, ops: &[OpRequest], unknown: BTreeSet<String>) {
        let mut g = Snap {
            who: who.to_owned(),
            latch: Some(world.latch_stamp()),
            unknown,
            now: world.now().as_unix_nanos(),
            ..Snap::default()
        };
        for op in ops {
            let t = &op.target;
            g.instruments
                .entry(t.clone())
                .or_insert_with(|| (world.instrument_enrolled(t), world.instrument_detached(t)));
            if t.starts_with("rd-") {
                g.handles
                    .entry(t.clone())
                    .or_insert_with(|| world.handle_version(t));
            }
            match op.op.as_str() {
                "operator.request" => {
                    g.nodes.entry(t.clone()).or_insert_with(|| world.node(t));
                    if let Ok(req) = operator::parse_args(&op.args) {
                        g.seen
                            .entry(req.source.clone())
                            .or_insert_with(|| world.seen(&req.source));
                    }
                }
                "capture.start" => {
                    g.specs
                        .entry(spec_key(t, &op.args))
                        .or_insert_with(|| world.capture_spec(t, &op.args));
                }
                _ => {}
            }
        }
        *self.lock() = g;
    }

    fn lock(&self) -> MutexGuard<'_, Snap> {
        self.snap.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl SawFacts for LiveFacts {
    fn latch_stamp(&self, who: &SawPrincipal) -> LatchStamp {
        let g = self.lock();
        match g.latch {
            Some(l) if g.who == who.as_str() => l,
            _ => START,
        }
    }

    fn instrument_enrolled(&self, id: &str) -> bool {
        self.lock().instruments.get(id).is_some_and(|i| i.0)
    }

    fn instrument_detached(&self, id: &str) -> bool {
        self.lock().instruments.get(id).is_some_and(|i| i.1)
    }

    fn handle_version(&self, who: &SawPrincipal, handle: &str) -> Option<String> {
        let g = self.lock();
        if g.who != who.as_str() {
            return None;
        }
        g.handles.get(handle).cloned().flatten()
    }

    fn outcome_unknown(&self, target: &str) -> bool {
        self.lock().unknown.contains(target)
    }

    fn node(&self, name: &str) -> Option<NodeInfo> {
        self.lock().nodes.get(name).cloned().flatten()
    }

    fn seen(&self, source: &str) -> Option<Seen> {
        self.lock().seen.get(source).cloned().flatten()
    }

    fn capture_spec(
        &self,
        target: &str,
        args: &serde_json::Map<String, Value>,
    ) -> Result<capture::Spec, capture::Refusal> {
        self.lock()
            .specs
            .get(&spec_key(target, args))
            .cloned()
            .unwrap_or(Err(capture::Refusal {
                code: "not_in_this_phase",
                reason: "this S.A.W. keeps no captures here",
            }))
    }

    fn now(&self) -> UtcNanos {
        UtcNanos::from_unix_nanos(self.lock().now)
    }
}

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
