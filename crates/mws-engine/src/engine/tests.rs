//! Tests of the engine over a toy tracker domain.

use super::*;
use crate::domain::{BatchCheck, Staged, StagedState, Vocabulary};
use crate::hold::MemoryHolds;
use crate::journal::{AtomicResult, Seq};
use crate::memory_journal::MemoryJournal;
use crate::principal::Assurance;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

#[derive(Debug, Clone, Default)]
struct Item {
    title: String,
    parent: Option<String>,
    links: Vec<(String, String)>,
    v: u64,
    cancelled: bool,
}

#[derive(Debug, Default)]
struct Store {
    items: BTreeMap<String, Item>,
    next: u64,
}

#[derive(Clone)]
struct Toy {
    st: Rc<RefCell<Store>>,
    prepares: Rc<Cell<usize>>,
    /// When set, `recheck` refuses every `item.update` (a rule with no read).
    recheck_refuses: Rc<Cell<bool>>,
}

fn ver(v: u64) -> Version {
    Version(format!("t{v}"))
}

fn exists(st: &Store, staged: &dyn Staged, id: &str) -> bool {
    match staged.state(id) {
        StagedState::Present(_) => true,
        StagedState::Gone => false,
        _ => st.items.contains_key(id),
    }
}

fn refuse(i: usize, at: &str, code: &str) -> Check {
    Check::Refused(vec![Problem {
        step: Some(i),
        at: at.into(),
        code: code.into(),
        message: code.into(),
        fix: "fix it".into(),
    }])
}

impl Toy {
    fn new() -> Self {
        let mut st = Store {
            next: 3,
            ..Store::default()
        };
        for id in ["T-1", "T-2"] {
            st.items.insert(
                id.into(),
                Item {
                    title: format!("item {id}"),
                    v: 1,
                    ..Item::default()
                },
            );
        }
        Self {
            st: Rc::new(RefCell::new(st)),
            prepares: Rc::new(Cell::new(0)),
            recheck_refuses: Rc::new(Cell::new(false)),
        }
    }

    fn bump(&self, id: &str) {
        self.st.borrow_mut().items.get_mut(id).unwrap().v += 1;
    }

    fn title(&self, id: &str) -> String {
        self.st.borrow().items[id].title.clone()
    }
}

impl Domain for Toy {
    fn vocabulary(&self) -> Vocabulary {
        Vocabulary {
            id: "toy/1".into(),
            kinds: vec![
                "item.cancel".into(),
                "item.create".into(),
                "item.link".into(),
                "item.update".into(),
            ],
        }
    }

    fn current_version(&self, target: &str) -> Option<Version> {
        self.st.borrow().items.get(target).map(|i| ver(i.v))
    }

    fn validate(&self, _ctx: &Ctx<'_>, i: usize, step: &Step, staged: &dyn Staged) -> Check {
        let st = self.st.borrow();
        match step.kind.as_str() {
            "item.create" => {
                let Some(title) = step.args.get("title").and_then(Value::as_str) else {
                    return refuse(i, "/args/title", "invalid_arguments");
                };
                if let Some(p) = step.args.get("parent").and_then(Value::as_str) {
                    if !(staged.has_handle(p) || exists(&st, staged, p)) {
                        return refuse(i, "/args/parent", "no_such_item");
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
                    return refuse(i, "/target", "invalid_arguments");
                };
                if !exists(&st, staged, t) {
                    return refuse(i, "/target", "no_such_item");
                }
                if step.kind == "item.update"
                    && st.items.get(t).map(|x| x.title.as_str())
                        == step.args.get("title").and_then(Value::as_str)
                {
                    return Check::NoOp;
                }
                let reads = st
                    .items
                    .get(t)
                    .map(|x| {
                        (
                            t.to_owned(),
                            step.if_version.clone().unwrap_or_else(|| ver(x.v)),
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
            _ => refuse(i, "/kind", "not_in_vocabulary"),
        }
    }

    fn validate_batch(&self, _c: &Ctx<'_>, steps: &[Step], _s: &dyn Staged) -> BatchCheck {
        let mut edges: Vec<(String, String)> = self
            .st
            .borrow()
            .items
            .iter()
            .flat_map(|(k, v)| v.links.iter().map(move |(_, to)| (k.clone(), to.clone())))
            .collect();
        let mut problems = Vec::new();
        for (i, s) in steps.iter().enumerate() {
            if s.kind != "item.link" {
                continue;
            }
            let (from, to) = (
                s.target.clone().unwrap_or_default(),
                s.args
                    .get("to")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            );
            // Does `to` already reach `from`?
            let mut seen = vec![to.clone()];
            let mut k = 0;
            while k < seen.len() {
                for (a, b) in &edges {
                    if *a == seen[k] && !seen.contains(b) {
                        seen.push(b.clone());
                    }
                }
                k += 1;
            }
            if seen.contains(&from) {
                problems.push(Problem {
                    step: Some(i),
                    at: "/args/to".into(),
                    code: "cycle".into(),
                    message: "would close a loop".into(),
                    fix: "drop the link".into(),
                });
            }
            edges.push((from, to));
        }
        BatchCheck {
            problems,
            warnings: vec!["batch warning".into()],
        }
    }

    fn recheck(&self, _ctx: &Ctx<'_>, planned: &PlannedStep) -> Result<(), Problem> {
        if self.recheck_refuses.get() && planned.step.kind == "item.update" {
            return Err(Problem {
                step: None,
                at: String::new(),
                code: "rule_changed".into(),
                message: "a rule changed".into(),
                fix: "plan again".into(),
            });
        }
        Ok(())
    }

    fn only_tightens(&self, step: &Step) -> bool {
        step.kind == "item.cancel"
    }

    fn apply(&mut self, _ctx: &Ctx<'_>, r: &Resolved) -> Result<Applied, Problem> {
        let mut st = self.st.borrow_mut();
        let step = &r.step;
        match step.kind.as_str() {
            "item.create" => {
                let id = format!("T-{}", st.next);
                st.next += 1;
                st.items.insert(
                    id.clone(),
                    Item {
                        title: step.args["title"].as_str().unwrap_or("").into(),
                        parent: step
                            .args
                            .get("parent")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        v: 1,
                        ..Item::default()
                    },
                );
                Ok(Applied {
                    target: Some(id),
                    before: None,
                    version: Some(ver(1)),
                    summary: "created".into(),
                })
            }
            _ => {
                let t = step.target.clone().unwrap_or_default();
                let it = st.items.get_mut(&t).ok_or_else(|| Problem {
                    step: Some(r.index),
                    at: "/target".into(),
                    code: "no_such_item".into(),
                    message: "gone".into(),
                    fix: String::new(),
                })?;
                let before = json!({"title": it.title});
                match step.kind.as_str() {
                    "item.update" => {
                        let title = step.args["title"].as_str().unwrap_or("");
                        if title == "FAIL_APPLY" {
                            return Err(Problem {
                                step: Some(r.index),
                                at: String::new(),
                                code: "store_full".into(),
                                message: "no room".into(),
                                fix: String::new(),
                            });
                        }
                        it.title = title.into();
                    }
                    "item.link" => it.links.push((
                        "blocks".into(),
                        step.args["to"].as_str().unwrap_or("").into(),
                    )),
                    _ => it.cancelled = true,
                }
                it.v += 1;
                Ok(Applied {
                    target: Some(t),
                    before: Some(before),
                    version: Some(ver(it.v)),
                    summary: "changed".into(),
                })
            }
        }
    }

    fn inverse(
        &self,
        step: &Step,
        before: Option<&Value>,
        after: Option<&Version>,
    ) -> Option<Step> {
        if step.kind != "item.update" {
            return None;
        }
        let title = before?.get("title")?.clone();
        Some(Step {
            kind: "item.update".into(),
            target: step.target.clone(),
            args: json!({ "title": title }).as_object().cloned()?,
            if_version: after.cloned(),
            bind: None,
            fences: BTreeMap::new(),
            for_each: None,
        })
    }

    fn prepare(
        &self,
        _ctx: &Ctx<'_>,
        r: &Resolved,
        earlier: &[Prepared],
        staged: &dyn Staged,
    ) -> Result<Prepared, Problem> {
        self.prepares.set(self.prepares.get() + 1);
        let st = self.st.borrow();
        let step = &r.step;
        if step.kind == "item.create" {
            let k = earlier
                .iter()
                .filter(|p| p.before.is_none() && p.target.is_some())
                .count();
            let id = format!("T-{}", st.next + k as u64);
            return Ok(Prepared {
                target: Some(id.clone()),
                before: None,
                after: Some(
                    json!({"title": step.args["title"], "parent": step.args.get("parent")}),
                ),
                version: None,
                records: vec![json!({"op": "create", "id": id, "args": step.args})],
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
                vec![json!({"op": step.kind, "id": t})]
            },
            summary: "prepared".into(),
        })
    }
}

fn who(agent: &str, session: &str) -> Principal {
    Principal {
        agent: agent.into(),
        session: session.into(),
        assurance: Assurance::SelfAsserted,
    }
}

fn step(kind: &str, target: Option<&str>, args: Value, bind: Option<&str>) -> Step {
    Step {
        kind: kind.into(),
        target: target.map(str::to_owned),
        args: args.as_object().cloned().unwrap_or_default(),
        if_version: None,
        bind: bind.map(str::to_owned),
        fences: BTreeMap::new(),
        for_each: None,
    }
}

fn ordered() -> (Engine<Toy, MemoryJournal, MemoryHolds>, Toy) {
    let toy = Toy::new();
    let cfg = EngineConfig::default();
    let holds = MemoryHolds::from_config(&cfg);
    let e = Engine::new(cfg, toy.clone(), MemoryJournal::ordered(), holds).unwrap();
    (e, toy)
}

fn atomic() -> (Engine<Toy, MemoryJournal, MemoryHolds>, Toy) {
    let toy = Toy::new();
    let cfg = EngineConfig::default();
    let holds = MemoryHolds::from_config(&cfg);
    let mut j = MemoryJournal::atomic();
    j.set_version("T-1", ver(1));
    j.set_version("T-2", ver(1));
    let e = Engine::new(cfg, toy.clone(), j, holds).unwrap();
    (e, toy)
}

fn c<'a>(p: &'a Principal, now_ms: u64) -> Ctx<'a> {
    Ctx {
        principal: p,
        now_ms,
    }
}

fn mws(r: &Receipt) -> Value {
    r.to_json()["mws"].clone()
}

fn refusal_code(r: &Receipt) -> String {
    r.to_json()["engine"]["refusal"]["code"]
        .as_str()
        .unwrap_or("")
        .to_owned()
}

fn family() -> Vec<Step> {
    vec![
        step("item.create", None, json!({"title": "Epic"}), Some("$e1")),
        step(
            "item.create",
            None,
            json!({"title": "A", "parent": "$e1"}),
            Some("$c1"),
        ),
        step(
            "item.create",
            None,
            json!({"title": "B", "parent": "$e1"}),
            None,
        ),
    ]
}

#[test]
fn ordered_handles_across_steps() {
    let (mut e, toy) = ordered();
    let p = who("a", "s1");
    let plan = e.plan(&c(&p, 0), family(), Guarantee::OrderedStop).unwrap();
    assert!(plan.id().starts_with("pl-"));
    assert_eq!(plan.next_call["tool"], "invoke_safe");
    assert_eq!(plan.next_call["arguments"]["plan_id"], plan.id());
    assert_eq!(plan.warnings, vec!["batch warning".to_string()]);
    let r = e.commit(&c(&p, 1), &plan.id(), &plan.suggested_key);
    let m = mws(&r);
    assert_eq!(m["outcome"], "applied", "{m}");
    assert_eq!(m["handles"]["$e1"], "T-3");
    assert_eq!(m["handles"]["$c1"], "T-4");
    assert_eq!(toy.st.borrow().items["T-4"].parent.as_deref(), Some("T-3"));
    assert_eq!(toy.st.borrow().items["T-5"].parent.as_deref(), Some("T-3"));
    assert_eq!(
        e.session_query(&p, &plan.suggested_key).unwrap()["mws"]["outcome"],
        "applied"
    );
}

#[test]
fn plan_refusals_have_locations() {
    let (mut e, _) = ordered();
    let p = who("a", "s1");
    let ctx = c(&p, 0);
    assert_eq!(
        e.plan(&ctx, vec![], Guarantee::OrderedStop)
            .unwrap_err()
            .code(),
        "invalid_arguments"
    );
    let many = (0..65)
        .map(|_| step("item.create", None, json!({"title": "x"}), None))
        .collect();
    assert!(e.plan(&ctx, many, Guarantee::OrderedStop).is_err());
    let mut fe = step("item.create", None, json!({"title": "x"}), None);
    fe.for_each = Some(json!([1]));
    assert_eq!(
        e.plan(&ctx, vec![fe], Guarantee::OrderedStop)
            .unwrap_err()
            .code(),
        "not_supported"
    );
    let bad = vec![step(
        "item.create",
        None,
        json!({"title": "x", "parent": "$nope"}),
        None,
    )];
    let err = e.plan(&ctx, bad, Guarantee::OrderedStop).unwrap_err();
    assert_eq!(err.problems[0].code, "no_such_handle");
    assert_eq!(err.problems[0].at, "/args/parent");
    let dup = vec![
        step("item.create", None, json!({"title": "x"}), Some("$a")),
        step("item.create", None, json!({"title": "y"}), Some("$a")),
        step("item.update", Some("T-9"), json!({"title": "y"}), None),
    ];
    let err = e.plan(&ctx, dup, Guarantee::OrderedStop).unwrap_err();
    assert_eq!(err.problems.len(), 2);
    assert_eq!(
        (err.problems[0].step, err.problems[1].step),
        (Some(1), Some(2))
    );
    assert_eq!(e.live_plans(), 0);
    let cyc = vec![
        step("item.link", Some("T-1"), json!({"to": "T-2"}), None),
        step("item.link", Some("T-2"), json!({"to": "T-1"}), None),
    ];
    let err = e.plan(&ctx, cyc, Guarantee::OrderedStop).unwrap_err();
    assert_eq!((err.code(), err.problems[0].step), ("cycle", Some(1)));
}

#[test]
fn stale_read_is_a_conflict_and_nothing_is_written() {
    let (mut e, toy) = ordered();
    let p = who("a", "s1");
    let mut s = step("item.update", Some("T-1"), json!({"title": "new"}), None);
    s.if_version = Some(ver(1));
    let plan = e.plan(&c(&p, 0), vec![s], Guarantee::AllOrNothing).unwrap();
    toy.bump("T-1");
    let r = e.commit(&c(&p, 1), &plan.id(), "key-conflict-1");
    let m = mws(&r);
    assert_eq!(
        (m["outcome"].as_str(), m["repeat"].as_str()),
        (Some("not_applied"), Some("read_first"))
    );
    let d = &r.to_json()["engine"]["refusal"];
    assert_eq!(
        (d["code"].as_str(), d["current"].as_str()),
        (Some("version_conflict"), Some("t2"))
    );
    assert_eq!(toy.title("T-1"), "item T-1");
    assert!(e.journal().records(1, 10).unwrap().is_empty());
    assert!(e.session_query(&p, "key-conflict-1").is_none());
}

#[test]
fn replay_across_two_sessions_of_one_agent() {
    let (mut e, toy) = ordered();
    let (s1, s2) = (who("a", "s1"), who("a", "s2"));
    let plan = e
        .plan(&c(&s1, 0), family(), Guarantee::OrderedStop)
        .unwrap();
    let first = e.commit(&c(&s1, 1), &plan.id(), "key-replay-1");
    assert_eq!(mws(&first)["outcome"], "applied");
    let again = e.commit(&c(&s2, 5), &plan.id(), "key-replay-1");
    let m = mws(&again);
    assert_eq!(m["replayed"], true);
    assert_eq!(m["outcome"], "applied");
    assert_eq!(m["handles"], mws(&first)["handles"]);
    assert_eq!(m["principal"]["session"], "s1");
    assert_eq!(toy.st.borrow().items.len(), 5);
    // Another agent's same key is its own.
    let other = who("b", "s1");
    let r = e.commit(&c(&other, 6), &plan.id(), "key-replay-1");
    assert_eq!(refusal_code(&r), "no_such_plan");
}

#[test]
fn key_reuse_with_a_different_request_is_refused() {
    let (mut e, toy) = ordered();
    let p = who("a", "s1");
    let one = e
        .plan(
            &c(&p, 0),
            vec![step("item.create", None, json!({"title": "one"}), None)],
            Guarantee::OrderedStop,
        )
        .unwrap();
    assert_eq!(
        mws(&e.commit(&c(&p, 1), &one.id(), "key-reuse-1"))["outcome"],
        "applied"
    );
    let two = e
        .plan(
            &c(&p, 2),
            vec![step("item.create", None, json!({"title": "two"}), None)],
            Guarantee::OrderedStop,
        )
        .unwrap();
    let r = e.commit(&c(&p, 3), &two.id(), "key-reuse-1");
    assert_eq!(mws(&r)["code"], "idempotency_key_reused");
    assert_eq!(toy.st.borrow().items.len(), 3);
    // The refused plan was not used up.
    assert_eq!(
        mws(&e.commit(&c(&p, 4), &two.id(), "key-reuse-2"))["outcome"],
        "applied"
    );
}

#[test]
fn plans_are_single_use_expire_and_belong_to_one_principal() {
    let (mut e, _) = ordered();
    let p = who("a", "s1");
    let mk = |e: &mut Engine<Toy, MemoryJournal, MemoryHolds>, now| {
        e.plan(
            &c(&p, now),
            vec![step("item.create", None, json!({"title": "x"}), None)],
            Guarantee::OrderedStop,
        )
        .unwrap()
    };
    let plan = mk(&mut e, 0);
    assert_eq!(
        mws(&e.commit(&c(&p, 1), &plan.id(), "key-single-1"))["outcome"],
        "applied"
    );
    assert_eq!(
        refusal_code(&e.commit(&c(&p, 2), &plan.id(), "key-single-2")),
        "no_such_plan"
    );
    let plan = mk(&mut e, 0);
    let ttl = e.config().plan_ttl_ms;
    assert_eq!(
        refusal_code(&e.commit(&c(&p, ttl + 1), &plan.id(), "key-single-3")),
        "plan_expired"
    );
    // Lapsed by a later plan call, then another principal probes the id.
    let plan = mk(&mut e, 10);
    let _ = mk(&mut e, ttl + 20);
    let other = who("b", "s1");
    assert_eq!(
        refusal_code(&e.commit(&c(&other, ttl + 21), &plan.id(), "key-single-4")),
        "no_such_plan"
    );
    assert_eq!(
        refusal_code(&e.commit(&c(&p, ttl + 21), &plan.id(), "key-single-4")),
        "plan_expired"
    );
    let bad = e.commit(&c(&p, 1), "pl-1", "bad key!");
    assert_eq!(refusal_code(&bad), "invalid_arguments");
}

#[test]
fn a_hold_blocks_a_write_but_not_a_tightening_step() {
    let (mut e, toy) = ordered();
    let (me, them) = (who("a", "s1"), who("b", "s1"));
    e.holds_mut().acquire(&them, "T-1", 60_000, 0).unwrap();
    let w = e
        .plan(
            &c(&me, 1),
            vec![step(
                "item.update",
                Some("T-1"),
                json!({"title": "mine"}),
                None,
            )],
            Guarantee::AllOrNothing,
        )
        .unwrap();
    let r = e.commit(&c(&me, 2), &w.id(), "key-hold-1");
    assert_eq!(refusal_code(&r), "locked");
    assert_eq!(r.to_json()["engine"]["refusal"]["held_by"], "b");
    assert_eq!(toy.title("T-1"), "item T-1");
    let t = e
        .plan(
            &c(&me, 3),
            vec![step("item.cancel", Some("T-1"), json!({}), None)],
            Guarantee::AllOrNothing,
        )
        .unwrap();
    assert_eq!(
        mws(&e.commit(&c(&me, 4), &t.id(), "key-hold-2"))["outcome"],
        "applied"
    );
    assert!(toy.st.borrow().items["T-1"].cancelled);
}

#[test]
fn ordered_stop_is_partial_and_all_or_nothing_is_unknown() {
    let steps = || {
        vec![
            step("item.update", Some("T-1"), json!({"title": "ok"}), None),
            step(
                "item.update",
                Some("T-2"),
                json!({"title": "FAIL_APPLY"}),
                None,
            ),
            step("item.create", None, json!({"title": "never"}), None),
        ]
    };
    let (mut e, toy) = ordered();
    let p = who("a", "s1");
    let plan = e.plan(&c(&p, 0), steps(), Guarantee::OrderedStop).unwrap();
    let m = mws(&e.commit(&c(&p, 1), &plan.id(), "key-stop-1"));
    assert_eq!(m["outcome"], "partial", "{m}");
    assert_eq!(m["items"][2]["outcome"], "not_attempted");
    assert_eq!(toy.title("T-1"), "ok");
    // The first step is a create, which the toy has no inverse for, so the
    // failure after it is still unknown (an update first would now roll back).
    let (mut e, _) = ordered();
    let mut unput = steps();
    unput[0] = step("item.create", None, json!({"title": "kept"}), None);
    let plan = e.plan(&c(&p, 0), unput, Guarantee::AllOrNothing).unwrap();
    let m = mws(&e.commit(&c(&p, 1), &plan.id(), "key-stop-2"));
    assert_eq!(m["outcome"], "unknown", "{m}");
    assert_eq!(e.journal().unsettled().unwrap().len(), 0);
}

fn fail_second() -> Vec<Step> {
    vec![
        step("item.update", Some("T-1"), json!({"title": "one"}), None),
        step("item.update", Some("T-2"), json!({"title": "two"}), None),
        step(
            "item.update",
            Some("T-2"),
            json!({"title": "FAIL_APPLY"}),
            None,
        ),
        step("item.create", None, json!({"title": "never"}), None),
    ]
}

#[test]
fn putback_all_or_nothing_rolls_back_landed_steps() {
    let (mut e, toy) = ordered();
    let p = who("a", "s1");
    let plan = e
        .plan(&c(&p, 0), fail_second(), Guarantee::AllOrNothing)
        .unwrap();
    let r = e.commit(&c(&p, 1), &plan.id(), "key-pb-1");
    let m = mws(&r);
    assert_eq!(m["outcome"], "not_applied", "{m}");
    assert_eq!(m["items"][0]["outcome"], "not_applied");
    assert_eq!(m["items"][0]["code"], "rolled_back");
    assert_eq!(m["items"][1]["code"], "rolled_back");
    assert_eq!(m["items"][2]["outcome"], "not_applied");
    assert!(m["items"][2].get("code").is_none_or(Value::is_null));
    assert_eq!(m["items"][3]["outcome"], "not_attempted");
    assert_eq!(m["changed"], json!([]));
    // The failed step's refusal is kept, with the put-back beside it.
    let refusal = &r.to_json()["engine"]["refusal"];
    assert_eq!(refusal["step"], 2, "{refusal}");
    assert_eq!(refusal["put_back"]["result"], "rolled_back");
    assert_eq!(refusal["put_back"]["steps"], json!([1, 0]));
    assert_eq!(toy.title("T-1"), "item T-1");
    assert_eq!(toy.title("T-2"), "item T-2");
    assert_eq!(e.journal().unsettled().unwrap().len(), 0);
    // The key stays bound: the same request replays, another is refused.
    let again = e.commit(&c(&p, 2), &plan.id(), "key-pb-1");
    assert_eq!(mws(&again)["replayed"], true);
    assert_eq!(mws(&again)["outcome"], "not_applied");
    assert_eq!(mws(&again)["items"][1]["code"], "rolled_back");
}

#[test]
fn putback_missing_inverse_is_unknown_and_names_the_step() {
    let (mut e, toy) = ordered();
    let p = who("a", "s1");
    let steps = vec![
        step("item.update", Some("T-1"), json!({"title": "one"}), None),
        step("item.create", None, json!({"title": "made"}), None),
        step(
            "item.update",
            Some("T-2"),
            json!({"title": "FAIL_APPLY"}),
            None,
        ),
    ];
    let plan = e.plan(&c(&p, 0), steps, Guarantee::AllOrNothing).unwrap();
    let r = e.commit(&c(&p, 1), &plan.id(), "key-pb-2");
    let m = mws(&r);
    assert_eq!(m["outcome"], "unknown", "{m}");
    assert_eq!(m["items"][0]["outcome"], "unknown");
    assert_eq!(m["items"][1]["outcome"], "unknown");
    let pb = &r.to_json()["engine"]["refusal"]["put_back"];
    assert_eq!(pb["step"], 1);
    assert_eq!(pb["reason"], "no_inverse");
    // Nothing was put back, since one landed step could not be.
    assert_eq!(toy.title("T-1"), "one");
}

#[test]
fn putback_failing_inverse_is_unknown_and_names_the_step() {
    let (mut e, toy) = ordered();
    // Putting T-1 back means writing this title, which the toy refuses.
    toy.st.borrow_mut().items.get_mut("T-1").unwrap().title = "FAIL_APPLY".into();
    let p = who("a", "s1");
    let plan = e
        .plan(&c(&p, 0), fail_second(), Guarantee::AllOrNothing)
        .unwrap();
    let r = e.commit(&c(&p, 1), &plan.id(), "key-pb-3");
    let m = mws(&r);
    assert_eq!(m["outcome"], "unknown", "{m}");
    // T-2 was put back; T-1's inverse failed, so it is the unknown one.
    assert_eq!(m["items"][1]["code"], "rolled_back");
    assert_eq!(m["items"][0]["outcome"], "unknown");
    let pb = &r.to_json()["engine"]["refusal"]["put_back"];
    assert_eq!(pb["step"], 0);
    assert_eq!(pb["reason"], "inverse_failed");
    assert_eq!(pb["code"], "store_full");
    assert_eq!(toy.title("T-2"), "item T-2");
    assert_eq!(toy.title("T-1"), "one");
    let again = mws(&e.commit(&c(&p, 2), &plan.id(), "key-pb-3"));
    assert_eq!(again["replayed"], true);
    assert_eq!(again["outcome"], "unknown");
}

#[test]
fn putback_ordered_stop_and_first_step_failure_are_unchanged() {
    let (mut e, toy) = ordered();
    let p = who("a", "s1");
    let plan = e
        .plan(&c(&p, 0), fail_second(), Guarantee::OrderedStop)
        .unwrap();
    let m = mws(&e.commit(&c(&p, 1), &plan.id(), "key-pb-4"));
    assert_eq!(m["outcome"], "partial", "{m}");
    assert_eq!(toy.title("T-1"), "one");
    let one = vec![step(
        "item.update",
        Some("T-2"),
        json!({"title": "FAIL_APPLY"}),
        None,
    )];
    let plan = e.plan(&c(&p, 2), one, Guarantee::AllOrNothing).unwrap();
    let m = mws(&e.commit(&c(&p, 3), &plan.id(), "key-pb-5"));
    assert_eq!(m["outcome"], "not_applied");
}

#[test]
fn atomic_commit_records_handles_and_minted_versions() {
    let (mut e, _) = atomic();
    let p = who("a", "s1");
    let mut steps = family();
    steps.push(step(
        "item.update",
        Some("T-1"),
        json!({"title": "same"}),
        None,
    ));
    steps.push(step(
        "item.update",
        Some("T-2"),
        json!({"title": "item T-2"}),
        None,
    ));
    let plan = e.plan(&c(&p, 0), steps, Guarantee::AllOrNothing).unwrap();
    let r = e.commit(&c(&p, 1), &plan.id(), "key-atomic-1");
    let m = mws(&r);
    assert_eq!(m["outcome"], "applied", "{m}");
    assert_eq!(m["handles"]["$c1"], "T-4");
    assert_eq!(m["items"][0]["version"], "mj:1");
    assert_eq!(m["items"][4]["id"], "T-2");
    let effects = e.journal().effects_of(1).unwrap();
    assert_eq!(effects.len(), 5);
    assert!(
        effects[4].is_empty(),
        "the no-op was prepared with empty records"
    );
    // Replay adds the minted versions too.
    let again = mws(&e.commit(&c(&who("a", "s9"), 2), &plan.id(), "key-atomic-1"));
    assert_eq!(again["replayed"], true);
    assert_eq!(again["items"][0]["version"], "mj:1");
    assert_eq!(e.journal().records(1, 10).unwrap().len(), 1);
}

#[test]
fn atomic_journal_conflict_and_fence() {
    let (mut e, _) = atomic();
    let p = who("a", "s1");
    let mut s = step("item.update", Some("T-1"), json!({"title": "x"}), None);
    s.if_version = Some(ver(1));
    let plan = e.plan(&c(&p, 0), vec![s], Guarantee::AllOrNothing).unwrap();
    // The journal's own version moved; the domain's did not.
    e.journal_mut().set_version("T-1", Version("other".into()));
    let r = e.commit(&c(&p, 1), &plan.id(), "key-atomic-2");
    assert_eq!(refusal_code(&r), "version_conflict");
    assert_eq!(r.to_json()["engine"]["refusal"]["current"], "other");
    assert!(e.journal().records(1, 10).unwrap().is_empty());
    // A hold in the journal's own store.
    e.journal_mut().set_version("T-1", ver(1));
    let them = who("b", "s1");
    e.journal_mut()
        .holds_mut()
        .acquire(&them, "T-1", 60_000, 0)
        .unwrap();
    let plan = e
        .plan(
            &c(&p, 2),
            vec![step(
                "item.update",
                Some("T-1"),
                json!({"title": "y"}),
                None,
            )],
            Guarantee::AllOrNothing,
        )
        .unwrap();
    assert_eq!(
        refusal_code(&e.commit(&c(&p, 3), &plan.id(), "key-atomic-3")),
        "locked"
    );
}

/// Wraps a journal and refuses the first `n` atomic commits with `IdTaken`.
struct Taken {
    inner: MemoryJournal,
    left: Cell<u32>,
}

impl Journal for Taken {
    fn mode(&self) -> Mode {
        self.inner.mode()
    }
    fn append_intent(&mut self, i: &Intent) -> Result<Seq, JournalError> {
        self.inner.append_intent(i)
    }
    fn append_outcome(&mut self, o: &Outcome) -> Result<Seq, JournalError> {
        self.inner.append_outcome(o)
    }
    fn commit_atomic(&mut self, b: &AtomicBatch) -> Result<AtomicResult, JournalError> {
        if self.left.get() > 0 {
            self.left.set(self.left.get() - 1);
            return Err(JournalError::IdTaken {
                target: "T-3".into(),
            });
        }
        self.inner.commit_atomic(b)
    }
    fn unsettled(&self) -> Result<Vec<(Seq, Intent)>, JournalError> {
        self.inner.unsettled()
    }
    fn records(&self, from: Seq, limit: usize) -> Result<Vec<Record>, JournalError> {
        self.inner.records(from, limit)
    }
}

fn taken(n: u32) -> (Engine<Toy, Taken, MemoryHolds>, Toy) {
    let toy = Toy::new();
    let cfg = EngineConfig::default();
    let holds = MemoryHolds::from_config(&cfg);
    let j = Taken {
        inner: MemoryJournal::atomic(),
        left: Cell::new(n),
    };
    (Engine::new(cfg, toy.clone(), j, holds).unwrap(), toy)
}

#[test]
fn id_taken_prepares_again_once() {
    let (mut e, toy) = taken(1);
    let p = who("a", "s1");
    let plan = e
        .plan(&c(&p, 0), family(), Guarantee::AllOrNothing)
        .unwrap();
    let m = mws(&e.commit(&c(&p, 1), &plan.id(), "key-taken-1"));
    assert_eq!(m["outcome"], "applied", "{m}");
    assert_eq!(toy.prepares.get(), 6, "three steps, prepared twice");

    let (mut e, toy) = taken(2);
    let plan = e
        .plan(&c(&p, 0), family(), Guarantee::AllOrNothing)
        .unwrap();
    let r = e.commit(&c(&p, 1), &plan.id(), "key-taken-2");
    assert_eq!(refusal_code(&r), "id_taken");
    assert_eq!(toy.prepares.get(), 6, "retried once, not more");
}

#[test]
fn atomic_tightening_step_mints_a_version_and_skips_the_hold() {
    let (mut e, _) = atomic();
    let (me, them) = (who("a", "s1"), who("b", "s1"));
    let hold = e
        .journal_mut()
        .holds_mut()
        .acquire(&them, "T-1", 60_000, 0)
        .unwrap();
    let mut stale = step("item.update", Some("T-1"), json!({"title": "z"}), None);
    stale.if_version = Some(ver(1));
    let later = e
        .plan(&c(&me, 0), vec![stale], Guarantee::AllOrNothing)
        .unwrap();
    let t = e
        .plan(
            &c(&me, 1),
            vec![step("item.cancel", Some("T-1"), json!({}), None)],
            Guarantee::AllOrNothing,
        )
        .unwrap();
    let m = mws(&e.commit(&c(&me, 2), &t.id(), "key-tight-1"));
    assert_eq!(m["outcome"], "applied", "{m}");
    assert!(m["items"][0]["version"].is_string(), "{m}");
    // Atomic mode: the effect is the journal's record, not the toy's store.
    assert_eq!(
        e.journal().effects_of(1).unwrap()[0][0]["op"],
        "item.cancel"
    );
    e.journal_mut()
        .holds_mut()
        .release(&them, &hold.id, 3)
        .unwrap();
    // The cancel moved T-1's version in the journal, so a write planned on
    // the version before it is refused.
    let r = e.commit(&c(&me, 3), &later.id(), "key-tight-2");
    assert_eq!(refusal_code(&r), "version_conflict");
}

// ---------------------------------------------------------------- EC-3

fn one_create(title: &str) -> Vec<Step> {
    vec![step("item.create", None, json!({"title": title}), None)]
}

#[test]
fn regression_ec3_key_is_checked_before_the_plan_id() {
    let (mut e, toy) = ordered();
    let p = who("a", "s1");
    let plan = e
        .plan(&c(&p, 0), one_create("x"), Guarantee::OrderedStop)
        .unwrap();
    let first = e.commit(&c(&p, 1), &plan.id(), "key-ec3-0001");
    assert_eq!(mws(&first)["outcome"], "applied");
    let items = toy.st.borrow().items.len();

    // The plan is consumed: the same key and the same plan id replay.
    let r = e.commit(&c(&p, 2), &plan.id(), "key-ec3-0001");
    assert_eq!(mws(&r)["replayed"], true);
    assert_eq!(mws(&r)["handles"], mws(&first)["handles"]);
    // An id that never existed replays too.
    let r = e.commit(&c(&p, 3), "pl-987654", "key-ec3-0001");
    assert_eq!(mws(&r)["replayed"], true);
    assert_eq!(mws(&r)["outcome"], "applied");
    // So does an id that is not a plan id at all.
    let r = e.commit(&c(&p, 3), "garbage", "key-ec3-0001");
    assert_eq!(mws(&r)["replayed"], true);

    // Long after the plan would have lapsed.
    let ttl = e.config().plan_ttl_ms;
    let r = e.commit(&c(&p, ttl * 10), &plan.id(), "key-ec3-0001");
    assert_eq!(mws(&r)["replayed"], true);

    // A lapsed plan under its own key still replays; a fresh key does not.
    let other = e
        .plan(&c(&p, 10), one_create("y"), Guarantee::OrderedStop)
        .unwrap();
    assert_eq!(
        mws(&e.commit(&c(&p, 11), &other.id(), "key-ec3-0002"))["outcome"],
        "applied"
    );
    let _ = e
        .plan(&c(&p, ttl + 100), one_create("z"), Guarantee::OrderedStop)
        .unwrap();
    let r = e.commit(&c(&p, ttl + 101), &other.id(), "key-ec3-0002");
    assert_eq!(mws(&r)["replayed"], true);
    let r = e.commit(&c(&p, ttl + 101), "pl-987654", "key-ec3-0003");
    assert_eq!(refusal_code(&r), "no_such_plan");
    // Nothing was applied again.
    assert_eq!(toy.st.borrow().items.len(), items + 1);
}

#[test]
fn regression_ec3_replay_with_a_dead_plan_id_in_atomic_mode() {
    let (mut e, _) = atomic();
    let p = who("a", "s1");
    let plan = e
        .plan(&c(&p, 0), one_create("x"), Guarantee::AllOrNothing)
        .unwrap();
    let first = e.commit(&c(&p, 1), &plan.id(), "key-ec3-0010");
    assert_eq!(mws(&first)["outcome"], "applied", "{first:?}");
    let r = e.commit(&c(&p, 2), "pl-987654", "key-ec3-0010");
    assert_eq!(mws(&r)["replayed"], true);
    assert_eq!(mws(&r)["handles"], mws(&first)["handles"]);
}

// ---------------------------------------------------------------- EC-1

struct MetaHook(Option<Value>);

impl HostHook for MetaHook {
    fn intent_meta(&mut self, ctx: &Ctx<'_>, plan: &PlanRecord) -> Option<Value> {
        self.0
            .clone()
            .map(|m| json!({"host": m, "agent": ctx.principal.agent, "plan": plan.id()}))
    }
}

fn first_intent(e: &Engine<Toy, MemoryJournal, MemoryHolds>) -> Intent {
    match e.journal().records(1, 10).unwrap().remove(0) {
        Record::Intent(_, i) | Record::Atomic(_, i, _, _) => i,
        other => panic!("not an intent: {other:?}"),
    }
}

#[test]
fn intent_meta_defaults_to_none_and_comes_from_the_hook() {
    let p = who("a", "s1");
    let (mut e, _) = ordered();
    let plan = e
        .plan(&c(&p, 0), one_create("x"), Guarantee::OrderedStop)
        .unwrap();
    e.commit(&c(&p, 1), &plan.id(), "key-meta-0001");
    assert_eq!(first_intent(&e).meta, None);

    for atomic_mode in [false, true] {
        let (e, _) = if atomic_mode { atomic() } else { ordered() };
        let mut e = e.with_hook(MetaHook(Some(json!({"latch": 3}))));
        let g = if atomic_mode {
            Guarantee::AllOrNothing
        } else {
            Guarantee::OrderedStop
        };
        let plan = e.plan(&c(&p, 0), one_create("x"), g).unwrap();
        let r = e.commit(&c(&p, 1), &plan.id(), "key-meta-0002");
        assert_eq!(mws(&r)["outcome"], "applied");
        let meta = first_intent(&e).meta.expect("meta journaled");
        assert_eq!(meta["host"], json!({"latch": 3}));
        assert_eq!(meta["agent"], "a");
        assert_eq!(meta["plan"], plan.id());
        // A replay returns the stored receipt and asks the hook for nothing.
        let again = e.commit(&c(&p, 2), &plan.id(), "key-meta-0002");
        assert_eq!(mws(&again)["replayed"], true);
    }
}

// ---------------------------------------------------------------- EC-4

#[cfg(unix)]
#[test]
fn ordered_receipt_carries_the_file_journals_chain_hash() {
    use crate::file_journal::FileJournal;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let dir = std::env::temp_dir().join(format!("mws-engine-ec4-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let me = std::fs::metadata(&dir).unwrap().uid();
    let cfg = EngineConfig::default();
    let holds = MemoryHolds::from_config(&cfg);
    let journal = FileJournal::open(&dir, me).unwrap();
    let mut e = Engine::new(cfg, Toy::new(), journal, holds)
        .unwrap()
        .with_hook(MetaHook(Some(json!({"k": 1}))));
    let p = who("a", "s1");
    let plan = e
        .plan(&c(&p, 0), one_create("x"), Guarantee::OrderedStop)
        .unwrap();
    let r = e.commit(&c(&p, 1), &plan.id(), "key-ec4-0001");
    let j = &r.to_json()["mws"]["journal"];
    assert_eq!(j["entry"], "jr-1");
    let chain = hex(&e.journal().entry_hash(1).unwrap());
    assert_eq!(j["sha256"], chain.as_str());
    // The chain hash is what the journal line starts with on disk.
    let text = std::fs::read_to_string(
        dir.join(crate::file_journal::JOURNAL_DIR)
            .join(crate::file_journal::JOURNAL_FILE),
    )
    .unwrap();
    assert!(text.starts_with(&chain), "{text}");
    // Replayed, the receipt still says the same.
    let again = e.commit(&c(&p, 2), "pl-987654", "key-ec4-0001");
    assert_eq!(again.to_json()["mws"]["journal"]["sha256"], chain.as_str());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_journal_without_a_chain_hash_keeps_the_intent_hash() {
    let (mut e, _) = ordered();
    let p = who("a", "s1");
    let plan = e
        .plan(&c(&p, 0), one_create("x"), Guarantee::OrderedStop)
        .unwrap();
    let r = e.commit(&c(&p, 1), &plan.id(), "key-ec4-0002");
    let want = sha_hex(&serde_json::to_vec(&first_intent(&e)).unwrap());
    assert_eq!(r.to_json()["mws"]["journal"]["sha256"], want.as_str());
}

// ------------------------------------------------------------ recheck hook

#[test]
fn recheck_refuses_at_commit_with_no_read_and_uses_the_plan_up() {
    let (mut e, toy) = ordered();
    let p = who("a", "s1");
    let upd = step("item.update", Some("T-1"), json!({"title": "new"}), None);
    let plan = e
        .plan(&c(&p, 0), vec![upd], Guarantee::AllOrNothing)
        .unwrap();
    // Nothing the plan read changed; only a rule with no version did.
    toy.recheck_refuses.set(true);
    let r = e.commit(&c(&p, 1), &plan.id(), "key-recheck-01");
    assert_eq!(mws(&r)["outcome"], "not_applied", "{r:?}");
    let d = &r.to_json()["engine"]["refusal"];
    assert_eq!(d["code"], "rule_changed");
    assert_eq!(d["step"], 0);
    assert!(d["fix"].as_str().unwrap().contains("the plan is used up"));
    assert_eq!(toy.title("T-1"), "item T-1");
    assert!(e.journal().records(1, 10).unwrap().is_empty());
    assert!(e.session_query(&p, "key-recheck-01").is_none());
    // Used up: the same plan id is gone, and the key is free for a new plan.
    toy.recheck_refuses.set(false);
    let again = e.commit(&c(&p, 2), &plan.id(), "key-recheck-01");
    assert_eq!(refusal_code(&again), "no_such_plan");
}

#[test]
fn the_default_recheck_judges_nothing() {
    let (mut e, _) = ordered();
    let p = who("a", "s1");
    let plan = e
        .plan(&c(&p, 0), one_create("x"), Guarantee::AllOrNothing)
        .unwrap();
    let r = e.commit(&c(&p, 1), &plan.id(), "key-recheck-02");
    assert_eq!(mws(&r)["outcome"], "applied");
}

// ------------------------------------------------------- plan_and_commit

#[test]
fn plan_and_commit_takes_no_slot_and_ignores_both_caps() {
    let cfg = EngineConfig {
        max_live_plans: 2,
        max_plans_per_principal: 1,
        ..EngineConfig::default()
    };
    let toy = Toy::new();
    let holds = MemoryHolds::from_config(&cfg);
    let mut e = Engine::new(cfg, toy.clone(), MemoryJournal::ordered(), holds).unwrap();
    let p = who("a", "s1");
    let q = who("b", "s1");
    e.plan(&c(&p, 0), one_create("a"), Guarantee::AllOrNothing)
        .unwrap();
    e.plan(&c(&q, 0), one_create("b"), Guarantee::AllOrNothing)
        .unwrap();
    // Both caps are full: a plan is refused, a direct commit is not.
    let full = e
        .plan(&c(&p, 0), one_create("c"), Guarantee::AllOrNothing)
        .unwrap_err();
    assert_eq!(full.code(), "too_many_plans");
    let r = e
        .plan_and_commit(
            &c(&p, 1),
            one_create("direct"),
            Guarantee::AllOrNothing,
            "key-direct-001",
        )
        .unwrap();
    assert_eq!(mws(&r)["outcome"], "applied", "{r:?}");
    assert_eq!(mws(&r)["object"]["kind"], "plan");
    assert_eq!(e.live_plans(), 2);
    // Intent first: one intent and its outcome are in the journal.
    assert_eq!(e.journal().records(1, 10).unwrap().len(), 2);
    // The key replays, and a replay builds nothing.
    let again = e
        .plan_and_commit(
            &c(&p, 2),
            one_create("direct"),
            Guarantee::AllOrNothing,
            "key-direct-001",
        )
        .unwrap();
    assert_eq!(mws(&again)["replayed"], true);
    assert_eq!(e.journal().records(1, 10).unwrap().len(), 2);
    // The id it used is not reusable as a plan.
    let gone = e.commit(
        &c(&p, 3),
        &mws(&r)["object"]["id"].as_str().unwrap().to_owned(),
        "key-direct-002",
    );
    assert_eq!(refusal_code(&gone), "no_such_plan");
}

#[test]
fn plan_and_commit_refuses_bad_steps_without_binding_the_key_and_rechecks() {
    let (mut e, toy) = ordered();
    let p = who("a", "s1");
    let bad = step("item.create", None, json!({}), None);
    let err = e
        .plan_and_commit(
            &c(&p, 0),
            vec![bad],
            Guarantee::AllOrNothing,
            "key-direct-010",
        )
        .unwrap_err();
    assert_eq!(err.code(), "invalid_arguments");
    assert!(e.session_query(&p, "key-direct-010").is_none());
    let bad_key = e
        .plan_and_commit(
            &c(&p, 0),
            one_create("x"),
            Guarantee::AllOrNothing,
            "no good",
        )
        .unwrap();
    assert_eq!(refusal_code(&bad_key), "invalid_arguments");
    // The recheck runs for a direct commit too.
    toy.recheck_refuses.set(true);
    let upd = step("item.update", Some("T-1"), json!({"title": "n"}), None);
    let r = e
        .plan_and_commit(
            &c(&p, 1),
            vec![upd],
            Guarantee::AllOrNothing,
            "key-direct-011",
        )
        .unwrap();
    assert_eq!(refusal_code(&r), "rule_changed");
    assert!(e.journal().records(1, 10).unwrap().is_empty());
}
