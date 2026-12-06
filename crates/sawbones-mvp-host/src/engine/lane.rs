//! The S.A.W.'s own state the safe kinds act on, and the effect of each kind:
//! holds (`hd-N`), notes (`nt-N`), the requests made to the person at the
//! S.A.W. (`operator.request`) and the captures (`capture.start`,
//! `capture.stop`, `job.cancel`).
//!
//! [`SawDomain`](super::SawDomain) owns one [`Lane`] and runs it from the
//! engine's `apply`. Everything here lives in memory: a restart forgets it.

use std::collections::BTreeMap;

use sawbones_policy::ops::OpKind;
use sawbones_reading::UtcNanos;
use serde_json::{Map, Value};

use super::check::HoldInfo;
use super::domain::SawFacts;
use crate::capture::{self, CaptureLane};
use crate::jobs::JobIds;
use crate::journal::Principal;
use crate::operator::{self, OperatorJobs};

/// The most notes the unit log holds (in memory).
pub const MAX_NOTES: usize = 1000;
/// The most holds the daemon keeps at once.
pub const MAX_HOLDS: usize = 256;

/// The daemon's holds. A hold's id, `hd-N`, is never reused.
#[derive(Debug, Default)]
pub struct HoldStore {
    next: u64,
    holds: BTreeMap<u64, HoldInfo>,
}

fn number(id: &str, prefix: &str) -> Option<u64> {
    id.strip_prefix(prefix)?.parse().ok()
}

impl HoldStore {
    /// The hold on an instrument, if any.
    #[must_use]
    pub fn on(&self, instrument: &str) -> Option<&HoldInfo> {
        self.holds.values().find(|h| h.instrument == instrument)
    }

    /// The hold with id `hd-N`.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&HoldInfo> {
        self.holds.get(&number(id, "hd-")?)
    }

    /// Every hold, oldest first.
    #[must_use]
    pub fn list(&self) -> Vec<&HoldInfo> {
        self.holds.values().collect()
    }

    pub(crate) fn acquire(&mut self, instrument: &str, who: &Principal) -> Option<HoldInfo> {
        if self.holds.len() >= MAX_HOLDS {
            return None;
        }
        self.next += 1;
        let h = HoldInfo {
            id: format!("hd-{}", self.next),
            instrument: instrument.to_owned(),
            principal: who.clone(),
        };
        self.holds.insert(self.next, h.clone());
        Some(h)
    }

    pub(crate) fn release(&mut self, id: &str) -> Option<HoldInfo> {
        self.holds.remove(&number(id, "hd-")?)
    }

    /// Puts a released hold back under its own id (the undo of a release).
    fn restore(&mut self, h: HoldInfo) {
        if let Some(n) = number(&h.id, "hd-") {
            self.holds.insert(n, h);
        }
    }
}

/// One note of the unit log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    /// Its id, `nt-N`.
    pub id: String,
    /// Who wrote it.
    pub principal: Principal,
    /// What was written.
    pub text: String,
    /// Whether the writer's latch was tripped at the time (design 9.1).
    pub written_under_taint: bool,
}

/// The unit log. A note's id, `nt-N`, is never reused.
#[derive(Debug, Default)]
pub struct NoteLog {
    next: u64,
    notes: Vec<Note>,
}

impl NoteLog {
    /// Every note, oldest first.
    #[must_use]
    pub fn notes(&self) -> &[Note] {
        &self.notes
    }

    pub(crate) fn add(&mut self, who: &Principal, text: &str, tainted: bool) -> Option<String> {
        if self.notes.len() >= MAX_NOTES {
            return None;
        }
        self.next += 1;
        let id = format!("nt-{}", self.next);
        self.notes.push(Note {
            id: id.clone(),
            principal: who.clone(),
            text: text.to_owned(),
            written_under_taint: tainted,
        });
        Some(id)
    }

    fn remove(&mut self, id: &str) {
        self.notes.retain(|n| n.id != id);
    }
}

/// What a landed step left, to undo it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Undo {
    /// Nothing to take back.
    None,
    /// A hold this call took: release it.
    ReleaseHold(String),
    /// A hold this call released: put it back.
    RestoreHold(HoldInfo),
    /// A note this call wrote.
    RemoveNote(String),
    /// A request this call made: cancel it.
    CancelJob(String),
    /// A capture this call started: ended as cancelled.
    CancelCapture(String),
}

/// What a step that ran left.
#[derive(Debug)]
pub struct Landed {
    /// The id it made or acted on.
    pub id: Option<String>,
    /// How to take it back.
    pub undo: Undo,
    /// Host-written text the reply carries (the instruction for the person).
    pub notice: Option<String>,
}

/// The holds, the notes, the requests and the captures, with the one
/// allocator of `job-N` handles.
pub struct Lane {
    pub(crate) holds: HoldStore,
    pub(crate) notes: NoteLog,
    pub(crate) jobs: OperatorJobs,
    pub(crate) captures: CaptureLane,
    pub(crate) ids: JobIds,
}

impl std::fmt::Debug for Lane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lane")
            .field("holds", &self.holds.list().len())
            .field("notes", &self.notes.notes().len())
            .finish_non_exhaustive()
    }
}

impl Lane {
    /// An empty lane whose job handles start above `job_start`.
    #[must_use]
    pub fn new(job_start: u64) -> Self {
        Lane {
            holds: HoldStore::default(),
            notes: NoteLog::default(),
            jobs: OperatorJobs::default(),
            captures: CaptureLane::default(),
            ids: JobIds::starting_after(job_start),
        }
    }

    /// The holds.
    #[must_use]
    pub fn holds(&self) -> &HoldStore {
        &self.holds
    }

    /// The unit log.
    #[must_use]
    pub fn notes(&self) -> &NoteLog {
        &self.notes
    }

    /// The requests made to the person at the S.A.W.
    #[must_use]
    pub fn jobs(&self) -> &OperatorJobs {
        &self.jobs
    }

    /// The request jobs, to change them (tests).
    #[must_use]
    pub fn jobs_mut(&mut self) -> &mut OperatorJobs {
        &mut self.jobs
    }

    /// The captures.
    #[must_use]
    pub fn captures(&self) -> &CaptureLane {
        &self.captures
    }

    /// Looks at every waiting request's source and judges the readings that
    /// arrived; each request that ends is written to the unit log as a
    /// host-written note. Called after each host tick.
    pub fn observe_jobs(
        &mut self,
        host: &crate::host::Host,
        handles: &mut dyn crate::handles::HandleBackend,
    ) {
        // Each running capture takes the readings that arrived and judges its
        // conditions; a stop condition ends the job, a mark condition adds a
        // mark. Both are kept in the job.
        let _ = self.captures.pump(host);
        // A capture that has ended gets its `rd-N`, owned by its principal.
        let _ = self.captures.mint_ended(host, handles);
        let finished = self.jobs.observe(host);
        // A request that ended on a reading keeps that reading as an `rd-N`
        // of its asker's (#550); the note says so.
        let minted = self.jobs.mint_ended(host, handles);
        for done in finished {
            // A full log drops the note; the job's own state still says how
            // it ended.
            let mut note = done.note;
            if let Some((_, n)) = minted.iter().find(|(id, _)| *id == done.id) {
                note.push_str(&format!(" The reading is kept as rd-{n}."));
            }
            let _ = self.notes.add(&done.principal, &note, done.tripped);
        }
    }

    /// Runs one step of a kind this lane has an effect for.
    ///
    /// # Errors
    ///
    /// The step's refusal code, with nothing changed.
    pub fn run(
        &mut self,
        kind: Option<OpKind>,
        target: &str,
        args: &Map<String, Value>,
        who: &Principal,
        tripped: bool,
        facts: &dyn SawFacts,
    ) -> Result<Landed, &'static str> {
        match kind {
            Some(OpKind::HoldAcquire) => match self.holds.on(target) {
                Some(h) if &h.principal == who => Ok(Landed {
                    id: Some(h.id.clone()),
                    undo: Undo::None,
                    notice: None,
                }),
                Some(_) => Err("held"),
                None => match self.holds.acquire(target, who) {
                    None => Err("store_full"),
                    Some(h) => Ok(Landed {
                        undo: Undo::ReleaseHold(h.id.clone()),
                        notice: None,
                        id: Some(h.id),
                    }),
                },
            },
            Some(OpKind::HoldRelease) => match self.holds.get(target) {
                None => Err("no_such_hold"),
                Some(h) if &h.principal != who => Err("not_permitted"),
                Some(_) => match self.holds.release(target) {
                    None => Err("no_such_hold"),
                    Some(h) => Ok(Landed {
                        id: Some(h.id.clone()),
                        undo: Undo::RestoreHold(h),
                        notice: None,
                    }),
                },
            },
            Some(OpKind::NoteAdd) => {
                let text = args.get("text").and_then(Value::as_str).unwrap_or("");
                match self.notes.add(who, text, tripped) {
                    None => Err("store_full"),
                    Some(id) => Ok(Landed {
                        undo: Undo::RemoveNote(id.clone()),
                        notice: None,
                        id: Some(id),
                    }),
                }
            }
            Some(OpKind::OperatorRequest) => {
                if !self.jobs.has_room() {
                    return Err("store_full");
                }
                let req = operator::parse_args(args).map_err(|_| "invalid_arguments")?;
                let node = facts.node(target).ok_or("no_such_node")?;
                let seen = facts.seen(&req.source);
                let at = facts.now();
                let job = self
                    .jobs
                    .start(
                        &mut self.ids,
                        who,
                        tripped,
                        target,
                        &req,
                        &node,
                        seen.as_ref(),
                        at,
                    )
                    .ok_or("store_full")?;
                let instrument = job.source.split('/').next().unwrap_or("");
                let text = format!("{}{}", job.text(), operator::jack_note(&node, instrument));
                let id = job.id.clone();
                Ok(Landed {
                    undo: Undo::CancelJob(id.clone()),
                    notice: Some(text),
                    id: Some(id),
                })
            }
            Some(OpKind::CaptureStart) => {
                if !self.captures.has_room() {
                    return Err("store_full");
                }
                let spec = facts.capture_spec(target, args).map_err(|r| r.code)?;
                let n = self.ids.allocate();
                self.captures
                    .start(n, who.as_str(), spec, facts.now().as_unix_nanos())
                    .map_err(|e| match e {
                        capture::StartError::AlreadyCapturing { .. } => "already_capturing",
                        capture::StartError::TooManyJobs | capture::StartError::NumberInUse => {
                            "store_full"
                        }
                    })?;
                let id = JobIds::handle(n);
                Ok(Landed {
                    undo: Undo::CancelCapture(id.clone()),
                    notice: None,
                    id: Some(id),
                })
            }
            Some(kind @ (OpKind::CaptureStop | OpKind::JobCancel)) => {
                let how = if kind == OpKind::CaptureStop {
                    capture::Ended::Stopped
                } else {
                    capture::Ended::Cancelled
                };
                match self
                    .captures
                    .act(target, who.as_str(), how, facts.now().as_unix_nanos())
                {
                    // A job that ended since the plan is a no-op, not a failure.
                    Ok(()) | Err(capture::ActError::NotRunning) => Ok(Landed {
                        undo: Undo::None,
                        notice: None,
                        id: Some(target.to_owned()),
                    }),
                    Err(capture::ActError::Unknown | capture::ActError::NotYours) => {
                        Err("no_such_job")
                    }
                }
            }
            Some(OpKind::TimemarkAdd) | None => Err("not_in_this_phase"),
        }
    }

    /// Takes back what a landed step left.
    pub fn undo(&mut self, undo: Undo, at: UtcNanos) {
        match undo {
            Undo::None => {}
            Undo::ReleaseHold(id) => {
                self.holds.release(&id);
            }
            Undo::RestoreHold(h) => self.holds.restore(h),
            Undo::RemoveNote(id) => self.notes.remove(&id),
            Undo::CancelJob(id) => self.jobs.cancel(&id),
            Undo::CancelCapture(id) => self.captures.cancel(&id, at.as_unix_nanos()),
        }
    }
}
