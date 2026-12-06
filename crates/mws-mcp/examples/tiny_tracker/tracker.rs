//! A toy tracker for the example host and the tests: items with
//! `item.create`, `item.update`, `item.link` and `item.cancel`, an in-memory
//! atomic journal and in-memory holds.
//!
//! In atomic mode the journal is the store: the engine never applies a step,
//! it appends the domain's effect records. [`TrackerJournal`] wraps
//! [`MemoryJournal`] and replays each committed batch's records into the
//! tracker's items, and takes the versions the journal minted. Holds live in
//! the same journal ([`TrackerHolds`] is a view of them), because the
//! atomic journal checks fences itself, under the append.
#![allow(dead_code)]

use mws_engine::config::EngineConfig;
use mws_engine::domain::{
    Check, Ctx, Domain, Prepared, Problem, Resolved, Staged, StagedState, Vocabulary,
};
use mws_engine::engine::Engine;
use mws_engine::hold::{Hold, HoldRefusal, HoldStore, MemoryHolds};
use mws_engine::journal::{
    AtomicBatch, AtomicResult, Intent, Journal, JournalError, Mode, Outcome, Record, Seq,
};
use mws_engine::memory_journal::MemoryJournal;
use mws_engine::principal::Principal;
use mws_engine::step::Step;
use mws_engine::version::Version;
use mws_mcp::{tool_error, tool_ok, HostTool, ToolCx};
use rmcp::model::{CallToolResult, JsonObject, Tool, ToolAnnotations};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

/// One item.
#[derive(Debug, Clone)]
pub struct Item {
    pub title: String,
    pub parent: Option<String>,
    pub links: Vec<String>,
    pub cancelled: bool,
    pub version: Version,
}

impl Item {
    fn to_json(&self, id: &str) -> Value {
        json!({
            "id": id, "title": self.title, "parent": self.parent,
            "links": self.links, "cancelled": self.cancelled, "version": self.version,
        })
    }
}

#[derive(Debug, Default)]
pub struct Store {
    pub items: BTreeMap<String, Item>,
    pub next: u64,
}

/// The tracker's items, shared by the domain and the journal.
pub type Shared = Arc<Mutex<Store>>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn problem(i: usize, at: &str, code: &str, message: &str, fix: &str) -> Problem {
    Problem {
        step: Some(i),
        at: at.into(),
        code: code.into(),
        message: message.into(),
        fix: fix.into(),
    }
}

fn refuse(i: usize, at: &str, code: &str, message: &str, fix: &str) -> Check {
    Check::Refused(vec![problem(i, at, code, message, fix)])
}

/// The tracker's domain.
#[derive(Debug, Clone)]
pub struct Tracker {
    st: Shared,
}

impl Tracker {
    fn exists(&self, staged: &dyn Staged, id: &str) -> bool {
        match staged.state(id) {
            StagedState::Present(_) => true,
            StagedState::Gone => false,
            _ => lock(&self.st).items.contains_key(id),
        }
    }
}

impl Domain for Tracker {
    fn vocabulary(&self) -> Vocabulary {
        Vocabulary {
            id: "tiny-tracker/1".into(),
            kinds: vec![
                "item.cancel".into(),
                "item.create".into(),
                "item.link".into(),
                "item.update".into(),
            ],
        }
    }

    fn current_version(&self, target: &str) -> Option<Version> {
        lock(&self.st).items.get(target).map(|i| i.version.clone())
    }

    fn validate(&self, _ctx: &Ctx<'_>, i: usize, step: &Step, staged: &dyn Staged) -> Check {
        match step.kind.as_str() {
            "item.create" => {
                let Some(title) = step.args.get("title").and_then(Value::as_str) else {
                    return refuse(
                        i,
                        "/args/title",
                        "invalid_arguments",
                        "title must be a string",
                        "send a title",
                    );
                };
                if let Some(p) = step.args.get("parent").and_then(Value::as_str) {
                    if !(staged.has_handle(p) || self.exists(staged, p)) {
                        return refuse(
                            i,
                            "/args/parent",
                            "no_such_item",
                            "the parent does not exist",
                            "name an existing item or an earlier $handle",
                        );
                    }
                }
                Check::WouldApply {
                    reads: vec![],
                    after: Some(json!({"title": title})),
                    warnings: vec![],
                }
            }
            "item.update" | "item.cancel" | "item.link" => {
                let Some(t) = step.target.as_deref() else {
                    return refuse(
                        i,
                        "/target",
                        "invalid_arguments",
                        "the step needs a target",
                        "send the item's id",
                    );
                };
                if !self.exists(staged, t) {
                    return refuse(
                        i,
                        "/target",
                        "no_such_item",
                        "no such item",
                        "name an existing item",
                    );
                }
                let st = lock(&self.st);
                let item = st.items.get(t);
                if item.is_some_and(|x| x.cancelled) && step.kind != "item.cancel" {
                    return refuse(
                        i,
                        "/target",
                        "item_cancelled",
                        "the item is cancelled",
                        "reopen is not supported",
                    );
                }
                if step.kind == "item.update" {
                    match step.args.get("title").and_then(Value::as_str) {
                        None => {
                            return refuse(
                                i,
                                "/args/title",
                                "invalid_arguments",
                                "title must be a string",
                                "send a title",
                            )
                        }
                        Some(new) if item.is_some_and(|x| x.title == new) => return Check::NoOp,
                        Some(_) => {}
                    }
                }
                if step.kind == "item.link" {
                    let to = step.args.get("to").and_then(Value::as_str);
                    match to {
                        None => {
                            return refuse(
                                i,
                                "/args/to",
                                "invalid_arguments",
                                "to must be an item id",
                                "send the linked item's id",
                            )
                        }
                        Some(to) if to == t => {
                            return refuse(
                                i,
                                "/args/to",
                                "cycle",
                                "an item cannot link to itself",
                                "link two different items",
                            )
                        }
                        Some(to) if !(staged.has_handle(to) || st.items.contains_key(to)) => {
                            return refuse(
                                i,
                                "/args/to",
                                "no_such_item",
                                "the linked item does not exist",
                                "name an existing item",
                            )
                        }
                        Some(_) => {}
                    }
                }
                let reads = item
                    .map(|x| {
                        (
                            t.to_owned(),
                            step.if_version.clone().unwrap_or_else(|| x.version.clone()),
                        )
                    })
                    .into_iter()
                    .collect();
                Check::WouldApply {
                    reads,
                    after: Some(json!({"touched": true})),
                    warnings: vec![],
                }
            }
            _ => refuse(
                i,
                "/kind",
                "not_in_vocabulary",
                "not a step kind of this tracker",
                "use item.create, item.update, item.link or item.cancel",
            ),
        }
    }

    fn only_tightens(&self, step: &Step) -> bool {
        step.kind == "item.cancel"
    }

    fn prepare(
        &self,
        _ctx: &Ctx<'_>,
        r: &Resolved,
        earlier: &[Prepared],
        staged: &dyn Staged,
    ) -> Result<Prepared, Problem> {
        let st = lock(&self.st);
        let step = &r.step;
        if step.kind == "item.create" {
            let made = earlier
                .iter()
                .filter(|p| p.before.is_none() && p.target.is_some())
                .count();
            let id = format!("T-{}", st.next + made as u64);
            return Ok(Prepared {
                target: Some(id.clone()),
                before: None,
                after: Some(
                    json!({"title": step.args.get("title"), "parent": step.args.get("parent")}),
                ),
                version: None,
                records: vec![json!({"op": "item.create", "id": id, "args": step.args})],
                summary: "created".into(),
            });
        }
        let t = step.target.clone().unwrap_or_default();
        let before = match staged.state(&t) {
            StagedState::Present(v) => Some(v),
            _ => st.items.get(&t).map(|i| json!({"title": i.title})),
        };
        let noop = step.kind == "item.update"
            && st.items.get(&t).map(|x| x.title.as_str())
                == step.args.get("title").and_then(Value::as_str);
        Ok(Prepared {
            target: Some(t.clone()),
            before,
            after: Some(json!({"touched": true})),
            version: None,
            records: if noop {
                vec![]
            } else {
                vec![json!({"op": step.kind, "id": t, "args": step.args})]
            },
            summary: "prepared".into(),
        })
    }
}

/// The atomic journal, which is also the tracker's store.
pub struct TrackerJournal {
    inner: Arc<Mutex<MemoryJournal>>,
    st: Shared,
}

impl TrackerJournal {
    fn apply(&self, batch: &AtomicBatch, minted: &[(String, Version)]) {
        let mut st = lock(&self.st);
        for rec in batch.effects.iter().flatten() {
            let id = rec["id"].as_str().unwrap_or_default().to_owned();
            let args = &rec["args"];
            match rec["op"].as_str() {
                Some("item.create") => {
                    st.items.insert(
                        id.clone(),
                        Item {
                            title: args["title"].as_str().unwrap_or_default().into(),
                            parent: args["parent"].as_str().map(str::to_owned),
                            links: vec![],
                            cancelled: false,
                            version: Version(String::new()),
                        },
                    );
                    if let Some(n) = id.strip_prefix("T-").and_then(|n| n.parse::<u64>().ok()) {
                        st.next = st.next.max(n + 1);
                    }
                }
                Some("item.update") => {
                    if let Some(it) = st.items.get_mut(&id) {
                        it.title = args["title"].as_str().unwrap_or_default().into();
                    }
                }
                Some("item.link") => {
                    if let Some(it) = st.items.get_mut(&id) {
                        it.links
                            .push(args["to"].as_str().unwrap_or_default().into());
                    }
                }
                Some("item.cancel") => {
                    if let Some(it) = st.items.get_mut(&id) {
                        it.cancelled = true;
                    }
                }
                _ => {}
            }
        }
        for (t, v) in minted {
            if let Some(it) = st.items.get_mut(t) {
                it.version = v.clone();
            }
        }
    }
}

impl Journal for TrackerJournal {
    fn mode(&self) -> Mode {
        Mode::Atomic
    }

    fn append_intent(&mut self, intent: &Intent) -> Result<Seq, JournalError> {
        lock(&self.inner).append_intent(intent)
    }

    fn append_outcome(&mut self, outcome: &Outcome) -> Result<Seq, JournalError> {
        lock(&self.inner).append_outcome(outcome)
    }

    fn commit_atomic(&mut self, batch: &AtomicBatch) -> Result<AtomicResult, JournalError> {
        {
            // Another writer may have taken an id the domain chose.
            let st = lock(&self.st);
            for rec in batch.effects.iter().flatten() {
                let id = rec["id"].as_str().unwrap_or_default();
                if rec["op"] == "item.create" && st.items.contains_key(id) {
                    return Err(JournalError::IdTaken { target: id.into() });
                }
            }
        }
        let result = lock(&self.inner).commit_atomic(batch)?;
        self.apply(batch, &result.versions);
        Ok(result)
    }

    fn unsettled(&self) -> Result<Vec<(Seq, Intent)>, JournalError> {
        lock(&self.inner).unsettled()
    }

    fn records(&self, from: Seq, limit: usize) -> Result<Vec<Record>, JournalError> {
        lock(&self.inner).records(from, limit)
    }
}

/// The holds, which live in the journal so that its atomic commit checks
/// fences against them.
pub struct TrackerHolds {
    inner: Arc<Mutex<MemoryJournal>>,
}

impl HoldStore for TrackerHolds {
    fn acquire(
        &mut self,
        who: &Principal,
        target: &str,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<Hold, HoldRefusal> {
        if lock(&self.inner).version(target).is_none() {
            return Err(HoldRefusal::NoSuchTarget);
        }
        lock(&self.inner)
            .holds_mut()
            .acquire(who, target, ttl_ms, now_ms)
    }

    fn release(&mut self, who: &Principal, hold_id: &str, now_ms: u64) -> Result<(), HoldRefusal> {
        lock(&self.inner).holds_mut().release(who, hold_id, now_ms)
    }

    fn on(&self, target: &str, now_ms: u64) -> Option<Hold> {
        lock(&self.inner).holds().on(target, now_ms)
    }

    fn list(&self, now_ms: u64) -> Result<Vec<Hold>, HoldRefusal> {
        lock(&self.inner).holds().list(now_ms)
    }
}

/// The engine config the example runs with.
#[must_use]
pub fn config() -> EngineConfig {
    EngineConfig::default()
}

/// A tracker engine seeded with `T-1` and `T-2`, an atomic journal and
/// in-memory holds.
///
/// # Panics
///
/// Never, in practice: a new in-memory journal has nothing to rebuild.
#[must_use]
pub fn engine() -> (Engine<Tracker, TrackerJournal, TrackerHolds>, Shared) {
    let cfg = config();
    let st: Shared = Arc::new(Mutex::new(Store {
        items: BTreeMap::new(),
        next: 3,
    }));
    let mut journal = MemoryJournal::atomic().with_holds(MemoryHolds::from_config(&cfg));
    for id in ["T-1", "T-2"] {
        let v = Version("v0".into());
        journal.set_version(id, v.clone());
        lock(&st).items.insert(
            id.into(),
            Item {
                title: format!("item {id}"),
                parent: None,
                links: vec![],
                cancelled: false,
                version: v,
            },
        );
    }
    let inner = Arc::new(Mutex::new(journal));
    let engine = Engine::new(
        cfg,
        Tracker { st: st.clone() },
        TrackerJournal {
            inner: inner.clone(),
            st: st.clone(),
        },
        TrackerHolds { inner },
    )
    .expect("an empty in-memory journal rebuilds");
    (engine, st)
}

/// `item_get {id}`: a host tool beside the built-in ones. It reads an item
/// and its version, which is what a caller passes as `if_version`.
pub struct ItemGet(pub Shared);

impl HostTool<Tracker, TrackerJournal, TrackerHolds> for ItemGet {
    fn definition(&self) -> Tool {
        let schema = json!({
            "type": "object",
            "properties": {"id": {"type": "string", "maxLength": 64}},
            "required": ["id"],
            "additionalProperties": false
        });
        Tool::new(
            "item_get",
            "Read one tracker item by id: its title, parent, links, whether it is cancelled, and the version to pass as if_version in plan.",
            Arc::new(schema.as_object().cloned().unwrap_or_default()),
        )
        .with_title("Read an item")
        .with_annotations(
            ToolAnnotations::new()
                .read_only(true)
                .destructive(false)
                .idempotent(true)
                .open_world(false),
        )
    }

    fn call(
        &self,
        _cx: ToolCx<'_, Tracker, TrackerJournal, TrackerHolds>,
        arguments: JsonObject,
    ) -> CallToolResult {
        let Some(id) = arguments.get("id").and_then(Value::as_str) else {
            return tool_error("invalid_arguments", "id must be a string");
        };
        match lock(&self.0).items.get(id) {
            Some(it) => tool_ok(it.to_json(id)),
            None => tool_error("no_such_item", "no such item"),
        }
    }
}
