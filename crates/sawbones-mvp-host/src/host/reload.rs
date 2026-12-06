//! Reloading a newly signed configuration on a running host: attach, detach
//! and driver version swap (`docs/driver-contract.md`, section 5; #534).
//!
//! The host's list of instruments only grows. A detached instrument stays in
//! its place as a tombstone ([`SlotState::Detached`]) with its last values, so
//! every map keyed by that place (the energy integrators, the joint watches,
//! the held readings) stays valid; an instrument added with the id of a
//! tombstone takes the tombstone's place.
//!
//! What a reload may change is deliberately small:
//!
//! - instruments by id: a new one is attached, one that is gone is detached,
//!   and one whose only change is its driver (version, hashes, paths of the
//!   same driver name) is swapped to the new version;
//! - nothing else. Any change to the rest of the file (the pairs, the nodes,
//!   the limits, the time source, the bench id), or to an existing
//!   instrument beyond its driver, is refused with a reason that says a
//!   restart is needed. That is the smallest correct rule: the pairs, nodes
//!   and per-instrument settings are read once at start by code that is not
//!   built to change under a running bench, and the owner's signature covers
//!   them all the same.
//!
//! A reload is planned in full before anything is touched
//! ([`Host::plan_reload`]), so a refused reload changes nothing.
//!
//! A host call never runs while a reload does: the host lives on one thread,
//! and an `invoke` ([`Host::configure`]) is a call on it. So a detach always
//! waits for an in-flight invoke to finish or reach its deadline, by
//! construction, and a swap never meets one.

use sawbones_reading::{Ident, UtcNanos};

use super::{Driver, Energy, Host, Kind, Slot, SlotState, SwapFailure};
use crate::config::{Config, DriverEntry, InstrumentConfig};
use sawbones_driver_host::Widening;
use sawbones_pinecil::{JointThresholds, JointWatch};

/// What happened to a driver, for the journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LifecycleKind {
    /// An instrument was attached.
    Attach,
    /// An instrument was detached.
    Detach,
    /// A driver was swapped to a new version.
    Swap,
    /// A swap failed and the old version kept the instrument.
    SwapFailed,
    /// A driver process crashed.
    Crash,
}

impl LifecycleKind {
    /// The closed word.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            LifecycleKind::Attach => "attach",
            LifecycleKind::Detach => "detach",
            LifecycleKind::Swap => "swap",
            LifecycleKind::SwapFailed => "swap_failed",
            LifecycleKind::Crash => "crash",
        }
    }
}

/// One lifecycle event of an instrument, for the journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleEvent {
    /// What happened.
    pub kind: LifecycleKind,
    /// The instrument.
    pub instrument: Ident,
    /// The driver concerned: the new one for an attach or a swap, the one
    /// that ran for a detach or a crash. `None` for a reader built into the
    /// daemon.
    pub driver: Option<DriverEntry>,
    /// The driver it replaced, for a swap or a failed swap.
    pub from: Option<DriverEntry>,
    /// What the new version asks for beyond the old one (a "widening").
    pub widening: Widening,
    /// The closed word of why a swap failed ([`SwapFailure::code`]).
    pub detail: Option<&'static str>,
    /// When the host clock said it happened.
    pub at: UtcNanos,
}

/// What a reload will do, found before anything is touched.
#[derive(Debug, Clone, Default)]
pub struct ReloadPlan {
    /// Ids of instruments to detach.
    pub detach: Vec<Ident>,
    /// Instruments whose driver is swapped, as the new configuration has them.
    pub swap: Vec<InstrumentConfig>,
    /// Instruments to attach.
    pub attach: Vec<InstrumentConfig>,
}

impl ReloadPlan {
    /// Whether the reload changes no instrument.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.detach.is_empty() && self.swap.is_empty() && self.attach.is_empty()
    }
}

/// Why a reload was refused. Nothing was changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReloadRefusal {
    /// The new configuration's serial is not above the running one's: a
    /// replay of an older (or the same) signed configuration.
    SerialNotHigher {
        /// The running configuration's serial.
        running: u64,
        /// The new one's.
        new: u64,
    },
    /// The new configuration changes something a reload does not apply.
    RestartNeeded(String),
}

impl std::fmt::Display for ReloadRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReloadRefusal::SerialNotHigher { running, new } => write!(
                f,
                "refused: the configuration's config_serial is {new}, not above the running {running}; a reload takes only a newer signed configuration (an older one would re-admit what a later one removed)"
            ),
            ReloadRefusal::RestartNeeded(what) => write!(
                f,
                "refused: {what}; a reload applies only added, removed and driver-swapped instruments, so this needs a restart of sawd (nothing was changed)"
            ),
        }
    }
}

/// What an applied reload did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReloadReport {
    /// The serial that was running.
    pub serial_from: u64,
    /// The serial now running.
    pub serial_to: u64,
    /// Instruments attached, with the state each was in when the reload
    /// returned (an attach is followed at once by the first open).
    pub attached: Vec<(Ident, String)>,
    /// Instruments detached.
    pub detached: Vec<Ident>,
    /// Instruments whose driver was swapped, with the new version.
    pub swapped: Vec<(Ident, String)>,
    /// Swaps that failed: the old version keeps the instrument. With why.
    pub failed: Vec<(Ident, SwapFailure)>,
    /// Swaps and attaches whose driver asks for more than the one before (a
    /// wider write list, command list or link set), by instrument.
    pub widened: Vec<(Ident, Vec<String>)>,
    /// The inventory epoch after the reload.
    pub epoch: u64,
}

impl ReloadReport {
    /// Host-written lines, for the caller of the reload.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut out = vec![format!(
            "reload applied: config_serial {} to {}, inventory epoch {}",
            self.serial_from, self.serial_to, self.epoch
        )];
        for (id, state) in &self.attached {
            out.push(format!("attached {id}: {state}"));
        }
        for id in &self.detached {
            out.push(format!("detached {id}"));
        }
        for (id, version) in &self.swapped {
            out.push(format!("swapped {id} to driver version {version}"));
        }
        for (id, why) in &self.failed {
            out.push(format!(
                "swap of {id} FAILED, the old driver version keeps it: {why}"
            ));
        }
        for (id, words) in &self.widened {
            out.push(format!(
                "WIDENING for {id}: the new driver asks for more than the one before ({})",
                words.join("; ")
            ));
        }
        out
    }
}

/// What differs outside the instruments, if anything: the first thing named.
fn outside_instruments(a: &Config, b: &Config) -> Option<&'static str> {
    let checks: [(&'static str, bool); 10] = [
        ("unit_id", a.unit_id != b.unit_id),
        ("poll_ms", a.poll_ms != b.poll_ms),
        ("history", a.history != b.history),
        ("allow_stimulus", a.allow_stimulus != b.allow_stimulus),
        ("max_volts", a.max_volts != b.max_volts),
        ("usb_sys_root", a.usb_sys_root != b.usb_sys_root),
        ("time_source", a.time_source != b.time_source),
        ("heartbeat_s", a.heartbeat_s != b.heartbeat_s),
        ("the pairs", a.pairs != b.pairs),
        ("the nodes", a.nodes != b.nodes),
    ];
    checks.into_iter().find(|(_, d)| *d).map(|(n, _)| n)
}

impl Host {
    /// Plans a reload of `new`: what would be attached, detached and
    /// swapped, or why it cannot be done. Touches nothing.
    ///
    /// # Errors
    ///
    /// [`ReloadRefusal`].
    pub fn plan_reload(&self, new: &Config) -> Result<ReloadPlan, ReloadRefusal> {
        if new.config_serial <= self.config.config_serial {
            return Err(ReloadRefusal::SerialNotHigher {
                running: self.config.config_serial,
                new: new.config_serial,
            });
        }
        if let Some(what) = outside_instruments(&self.config, new) {
            return Err(ReloadRefusal::RestartNeeded(format!(
                "the new configuration changes {what}, which is not an instrument"
            )));
        }
        let mut plan = ReloadPlan::default();
        for slot in self.slots.iter().filter(|s| !s.is_detached()) {
            let id = slot.config.id.clone();
            let Some(wanted) = new.instruments.iter().find(|c| c.id == id) else {
                plan.detach.push(id);
                continue;
            };
            if *wanted == slot.config {
                continue;
            }
            let mut a = slot.config.clone();
            let mut b = wanted.clone();
            a.driver = None;
            b.driver = None;
            if a != b {
                return Err(ReloadRefusal::RestartNeeded(format!(
                    "instrument {id} changes in more than its driver"
                )));
            }
            match (&slot.config.driver, &wanted.driver) {
                (Some(old), Some(new_driver)) if old.name == new_driver.name => {
                    plan.swap.push(wanted.clone());
                }
                _ => {
                    return Err(ReloadRefusal::RestartNeeded(format!(
                        "instrument {id} changes its driver's name, or gains or loses one"
                    )));
                }
            }
        }
        for wanted in &new.instruments {
            let present = self
                .slots
                .iter()
                .any(|s| !s.is_detached() && s.config.id == wanted.id);
            if !present {
                plan.attach.push(wanted.clone());
            }
        }
        if (!plan.swap.is_empty() || !plan.attach.is_empty()) && self.attacher.is_none() {
            return Err(ReloadRefusal::RestartNeeded(
                "this host was built without a way to attach drivers".to_owned(),
            ));
        }
        Ok(plan)
    }

    /// Applies a newly signed configuration: attaches the instruments it adds,
    /// detaches the ones it drops, swaps the drivers it moves to a new
    /// version. The caller has verified the signature; this checks the rest
    /// ([`Host::plan_reload`]) and refuses, changing nothing, what it cannot
    /// apply.
    ///
    /// A swap that fails leaves the old driver serving and is reported in
    /// [`ReloadReport::failed`]; the rest of the reload is still applied.
    ///
    /// # Errors
    ///
    /// [`ReloadRefusal`], before anything was changed.
    pub fn reload(&mut self, new: Config) -> Result<ReloadReport, ReloadRefusal> {
        let plan = self.plan_reload(&new)?;
        let now = self.clock.now();
        let mut report = ReloadReport {
            serial_from: self.config.config_serial,
            serial_to: new.config_serial,
            ..ReloadReport::default()
        };
        let mut adopted = new.clone();
        for id in &plan.detach {
            self.detach_slot(id, now);
            report.detached.push(id.clone());
        }
        for wanted in &plan.swap {
            let (result, words) = self.swap_slot(wanted, now);
            if !words.is_empty() {
                report.widened.push((wanted.id.clone(), words));
            }
            match result {
                Ok(()) => report.swapped.push((wanted.id.clone(), version_of(wanted))),
                Err(why) => {
                    // The old version keeps the instrument, so the running
                    // configuration keeps its entry for it.
                    if let (Some(old), Some(entry)) = (
                        self.slots.iter().find(|s| s.config.id == wanted.id),
                        adopted.instruments.iter_mut().find(|c| c.id == wanted.id),
                    ) {
                        *entry = old.config.clone();
                    }
                    report.failed.push((wanted.id.clone(), why));
                }
            }
        }
        let mut attached_slots = Vec::new();
        for wanted in &plan.attach {
            self.attach_slot(wanted, now);
            attached_slots.push(wanted.id.clone());
        }
        self.config = adopted;
        // The new instruments are opened now, so the report says how they
        // came up; every other instrument is polled only if it was due.
        if !attached_slots.is_empty() {
            self.tick();
        }
        for id in attached_slots {
            let state = self
                .slot(id.as_str())
                .map_or_else(String::new, |s| s.state().describe());
            report.attached.push((id, state));
        }
        report.epoch = self.epoch;
        self.last_reload = Some(report.clone());
        Ok(report)
    }

    fn bump_epoch(&mut self) {
        self.epoch = self.epoch.saturating_add(1);
    }

    /// Stops polling `id`, closes its driver (with the close deadline, then a
    /// kill; a driver program does that when it is dropped) and keeps the
    /// place with its last values, stale.
    fn detach_slot(&mut self, id: &Ident, now: UtcNanos) {
        let Some(i) = self
            .slots
            .iter()
            .position(|s| !s.is_detached() && s.config.id == *id)
        else {
            return;
        };
        let slot = &mut self.slots[i];
        let driver = slot.config.driver.clone();
        slot.driver = None;
        slot.state = SlotState::Detached;
        slot.detached_at = Some(now);
        slot.withheld_since = None;
        if let Some(c) = &mut slot.capture {
            if c.is_live() {
                *c = crate::taps::CaptureState::StoppedAtFault;
            }
        }
        self.bump_epoch();
        self.events.push(LifecycleEvent {
            kind: LifecycleKind::Detach,
            instrument: id.clone(),
            driver,
            from: None,
            widening: Widening::default(),
            detail: None,
            at: now,
        });
    }

    /// Adds `config` as a new instrument, in a tombstone's place if one has
    /// its id.
    fn attach_slot(&mut self, config: &InstrumentConfig, now: UtcNanos) {
        let opener = match self.attacher.as_mut() {
            Some(a) => a.opener(config),
            None => return,
        };
        let slot = Slot::fresh(config.clone(), opener, now);
        let place = self
            .slots
            .iter()
            .position(|s| s.is_detached() && s.config.id == config.id);
        let i = match place {
            Some(i) => {
                self.slots[i] = slot;
                i
            }
            None => {
                self.slots.push(slot);
                self.slots.len() - 1
            }
        };
        self.energy.remove(&i);
        self.watches.remove(&i);
        if config.kind == Kind::Km003c {
            self.energy.insert(i, Energy::new(config.poll_ms));
        }
        if config.kind == Kind::Pinecil {
            if let Ok(w) = JointWatch::new(JointThresholds::default()) {
                self.watches.insert(i, w);
            }
        }
        self.bump_epoch();
        self.events.push(LifecycleEvent {
            kind: LifecycleKind::Attach,
            instrument: config.id.clone(),
            driver: config.driver.clone(),
            from: None,
            widening: Widening::default(),
            detail: None,
            at: now,
        });
    }

    /// Swaps the driver of an instrument to the version `wanted` names. The
    /// new version is admitted first (hashes checked, sealed copy made); then,
    /// if a driver is running, it is started beside the old one, must open as
    /// the pinned instrument, and only then takes over the link. On any
    /// failure the old one keeps it. Returns the words of the widening.
    fn swap_slot(
        &mut self,
        wanted: &InstrumentConfig,
        now: UtcNanos,
    ) -> (Result<(), SwapFailure>, Vec<String>) {
        let Some(i) = self
            .slots
            .iter()
            .position(|s| !s.is_detached() && s.config.id == wanted.id)
        else {
            return (Err(SwapFailure::Closed), Vec::new());
        };
        let from = self.slots[i].config.driver.clone();
        let Some(mut attacher) = self.attacher.take() else {
            return (
                Err(SwapFailure::NotAdmitted(
                    "this host has no way to admit a driver".to_owned(),
                )),
                Vec::new(),
            );
        };
        let outcome = match attacher.admit(wanted) {
            Err(why) => Err((SwapFailure::NotAdmitted(why), Widening::default())),
            Ok(to) => match self.slots[i].driver.as_mut() {
                Some(Driver::Configurable(m)) => {
                    let widening = m.swap_widening(&to);
                    match m.swap_driver(to) {
                        Ok(()) => Ok(widening),
                        Err(why) => Err((why, widening)),
                    }
                }
                Some(Driver::Sensor(s)) => {
                    let widening = s.swap_widening(&to);
                    match s.swap_driver(to) {
                        Ok(()) => Ok(widening),
                        Err(why) => Err((why, widening)),
                    }
                }
                Some(Driver::Tap(t)) => {
                    let widening = t.swap_widening(&to);
                    match t.swap_driver(to) {
                        Ok(()) => Ok(widening),
                        Err(why) => Err((why, widening)),
                    }
                }
                // Nothing runs now (it is withheld, or waiting to be opened):
                // the new version is what the next open starts.
                _ => Ok(Widening::default()),
            },
        };
        let result = match outcome {
            Ok(widening) => {
                let opener = attacher.opener(wanted);
                let slot = &mut self.slots[i];
                slot.config = wanted.clone();
                slot.opener = opener;
                // The new process has its own crash count.
                slot.crashes_seen = 0;
                slot.crash_new = 0;
                self.bump_epoch();
                let words = widening.words();
                self.events.push(LifecycleEvent {
                    kind: LifecycleKind::Swap,
                    instrument: wanted.id.clone(),
                    driver: wanted.driver.clone(),
                    from,
                    widening,
                    detail: None,
                    at: now,
                });
                (Ok(()), words)
            }
            Err((why, widening)) => {
                let words = widening.words();
                self.events.push(LifecycleEvent {
                    kind: LifecycleKind::SwapFailed,
                    instrument: wanted.id.clone(),
                    driver: wanted.driver.clone(),
                    from,
                    widening,
                    detail: Some(why.code()),
                    at: now,
                });
                (Err(why), words)
            }
        };
        self.attacher = Some(attacher);
        result
    }

    /// Turns the crashes the last poll of slot `i` saw into one event.
    pub(super) fn note_crash(&mut self, i: usize, now: UtcNanos) {
        let slot = &mut self.slots[i];
        if slot.crash_new == 0 {
            return;
        }
        slot.crash_new = 0;
        self.events.push(LifecycleEvent {
            kind: LifecycleKind::Crash,
            instrument: slot.config.id.clone(),
            driver: slot.config.driver.clone(),
            from: None,
            widening: Widening::default(),
            detail: None,
            at: now,
        });
    }
}

fn version_of(config: &InstrumentConfig) -> String {
    config
        .driver
        .as_ref()
        .map_or_else(String::new, |d| d.version.clone())
}
