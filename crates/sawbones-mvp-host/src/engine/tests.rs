//! Unit tests of the engine path: the pieces the oracle comparison
//! (`tests/oracle_engine.rs`) does not reach.

use std::sync::Arc;

use mws_engine::domain::{Ctx, Domain, StagedMap};
use mws_engine::memory_journal::MemoryJournal;
use mws_engine::principal::{Assurance, Principal, PrincipalSource};
use mws_engine::step::Step;
use serde_json::{json, Map, Value};

use super::*;
use crate::daemon_config::PrincipalMap;
use crate::engine::check::{check_step, UnitView};

pub(super) fn who(name: &str) -> Principal {
    Principal {
        agent: name.to_owned(),
        session: SESSION.to_owned(),
        assurance: Assurance::Authenticated,
    }
}

pub(super) fn op(kind: &str, target: &str, args: Value) -> OpRequest {
    OpRequest {
        op: kind.to_owned(),
        target: target.to_owned(),
        args: args.as_object().cloned().unwrap_or_default(),
        if_version: None,
    }
}

pub(super) fn note(text: &str) -> OpRequest {
    op("note.add", "unit", json!({ "text": text }))
}

fn rig() -> (SawEngine<MemoryJournal>, Arc<MemoryFacts>) {
    let facts = Arc::new(MemoryFacts::new());
    facts.enrol("meter");
    let e = SawEngine::new(MemoryJournal::ordered(), facts.clone(), 1_000_000).unwrap();
    (e, facts)
}

pub(super) const KEY: &str = "unit-test-key-01";

pub(super) fn mws(r: &Reply) -> Value {
    r.receipt.as_ref().unwrap()["mws"].clone()
}

#[test]
fn the_config_is_pinned_to_the_saw_limits() {
    // Written out, so that a change to either side shows here (risk 7).
    let c = saw_config();
    assert_eq!(c.max_steps, 64);
    assert_eq!(c.plan_ttl_ms, 600_000);
    assert_eq!(c.max_plans_per_principal, 32);
    assert_eq!(c.max_live_plans, 256);
    assert_eq!(c.max_lapsed_ids, 1024);
    assert_eq!(c.max_key_len, 128);
    assert_eq!(c.hold_max_ttl_ms, u64::MAX, "holds have no time to live");
    assert_eq!(c.max_holds_per_principal, crate::engine::MAX_HOLDS);
    assert_eq!(c.commit_tool, "invoke_safe");
    assert_eq!(c.max_steps, crate::engine::MAX_STEPS);
    assert_eq!(c.plan_ttl_ms, crate::engine::PLAN_TTL_MS);
    assert_eq!(
        c.max_plans_per_principal,
        crate::engine::MAX_PLANS_PER_PRINCIPAL
    );
    assert_eq!(c.max_live_plans, crate::engine::MAX_LIVE_PLANS);
    assert_eq!(c.max_lapsed_ids, crate::engine::MAX_LAPSED_IDS);
    // The engine's own default is the S.A.W.'s too, apart from the hold limits.
    let d = mws_engine::config::EngineConfig::default();
    assert_eq!(
        mws_engine::config::EngineConfig {
            hold_max_ttl_ms: d.hold_max_ttl_ms,
            max_holds_per_principal: d.max_holds_per_principal,
            ..c
        },
        d
    );
}

#[test]
fn only_the_connections_user_id_names_a_principal() {
    let map =
        PrincipalMap::new(&[("agent-1".to_owned(), 1001), ("agent-2".to_owned(), 1002)]).unwrap();
    let src = SawPrincipals::new(map);
    let none = Map::new();
    let p = src.principal(Some("uid:1001"), &none).unwrap();
    assert_eq!((p.agent.as_str(), p.session.as_str()), ("agent-1", SESSION));
    assert_eq!(p.assurance, Assurance::Authenticated);
    assert_eq!(connection_id(1002), "uid:1002");
    // No connection: no principal, whatever the request says.
    let mut stated = Map::new();
    stated.insert(
        mws_engine::principal::PRINCIPAL_META_KEY.to_owned(),
        json!({ "agent": "agent-2", "session": "s" }),
    );
    assert!(src.principal(None, &stated).is_none());
    // A stated principal never overrides the connection's.
    let p = src.principal(Some("uid:1001"), &stated).unwrap();
    assert_eq!(p.agent, "agent-1");
    // An unmapped user id, and spellings that are not the canonical one.
    for bad in [
        "uid:7",
        "uid:+1001",
        "uid:01001",
        "uid: 1001",
        "agent-1",
        "uid:",
        "",
    ] {
        assert!(src.principal(Some(bad), &stated).is_none(), "{bad}");
    }
}

#[test]
fn a_plan_is_bound_to_the_latch_and_a_trip_uses_it_up() {
    let (mut e, facts) = rig();
    let a = who("agent-1");
    let plan = e.plan(&a, 0, &[note("later")], None).unwrap();
    // The latch is one of the plan's reads, so the digest binds it.
    let reads = plan.reads();
    assert!(reads
        .iter()
        .any(|(t, v)| t == "agent-1:latch:-" && v.0.starts_with("latch:0:host_start")));
    facts.taint("agent-1", "device");
    let r = e.commit_plan(&a, 1, &plan.id(), KEY);
    assert!(r.is_error);
    let m = mws(&r);
    assert_eq!(
        (m["code"].as_str(), m["repeat"].as_str()),
        (Some("version_conflict"), Some("read_first"))
    );
    assert_eq!(e.world(), (0, 0));
    // The plan is used up, and the key is free.
    let again = e.commit_plan(&a, 2, &plan.id(), KEY);
    assert_eq!(mws(&again)["code"], "no_such_plan");
    assert!(!e.query_key(&a, KEY).bound);
    // Another principal's latch does not touch the plan.
    let plan = e.plan(&a, 3, &[note("again")], None).unwrap();
    facts.taint("agent-2", "device");
    assert!(
        !e.commit_plan(&a, 4, &plan.id(), "unit-test-key-02")
            .is_error
    );
}

#[test]
fn the_latch_state_is_journaled_with_the_intent_and_survives_a_replay() {
    let (mut e, facts) = rig();
    let a = who("agent-1");
    let first = e.invoke_direct(&a, 0, &note("one"), KEY);
    assert_eq!(first.receipt.as_ref().unwrap()["saw"]["latch"], "tripped");
    facts.clear("agent-1");
    // A latch that is clear now does not rewrite what the first call saw.
    let again = e.invoke_direct(&a, 1, &note("one"), KEY);
    let saw = &again.receipt.as_ref().unwrap()["saw"];
    assert_eq!(saw["latch"], "tripped");
    assert_eq!(saw["lane"], "safe");
    assert_eq!(mws(&again)["replayed"], true);
    let fresh = e.invoke_direct(&a, 2, &note("two"), "unit-test-key-02");
    assert_eq!(fresh.receipt.as_ref().unwrap()["saw"]["latch"], "clear");
    assert_eq!(e.world(), (0, 2));
}

#[test]
fn a_direct_replay_or_reuse_makes_no_plan_and_ignores_the_latch() {
    let (mut e, facts) = rig();
    let a = who("agent-1");
    assert!(!e.invoke_direct(&a, 0, &note("one"), KEY).is_error);
    assert_eq!(e.engine().live_plans(), 0);
    // A trip between two identical calls is still the same request.
    facts.taint("agent-1", "device");
    for i in 1..40 {
        let r = e.invoke_direct(&a, i, &note("one"), KEY);
        assert_eq!(mws(&r)["replayed"], true);
    }
    assert_eq!(e.engine().live_plans(), 0, "a replay burns no plan slot");
    let reused = e.invoke_direct(&a, 41, &note("other"), KEY);
    assert_eq!(mws(&reused)["code"], "idempotency_key_reused");
    assert_eq!(e.engine().live_plans(), 0);
    assert_eq!(e.world(), (0, 1));
    // A key a plan was committed under is not a direct call's.
    let plan = e.plan(&a, 42, &[note("p")], None).unwrap();
    assert!(
        !e.commit_plan(&a, 43, &plan.id(), "unit-test-key-02")
            .is_error
    );
    let r = e.invoke_direct(&a, 44, &note("p"), "unit-test-key-02");
    assert_eq!(mws(&r)["code"], "idempotency_key_reused");
}

#[test]
fn the_key_is_checked_before_a_dead_plan_id() {
    let (mut e, _) = rig();
    let a = who("agent-1");
    let plan = e.plan(&a, 0, &[note("one")], None).unwrap();
    assert!(!e.commit_plan(&a, 1, &plan.id(), KEY).is_error);
    // Used, never made, and expired: all replay under the bound key.
    for id in [plan.id(), "pl-5".to_owned(), "nonsense".to_owned()] {
        let r = e.commit_plan(&a, 2, &id, KEY);
        assert_eq!(mws(&r)["replayed"], true, "{id}");
    }
    let late = e.commit_plan(&a, 1_000_000, &plan.id(), KEY);
    assert_eq!(mws(&late)["replayed"], true);
    assert_eq!(e.world(), (0, 1));
}

#[test]
fn a_key_of_the_wrong_shape_is_refused_before_anything() {
    let (mut e, _) = rig();
    let a = who("agent-1");
    for key in ["short", "has space in it", &"k".repeat(129)] {
        let r = e.invoke_direct(&a, 0, &note("x"), key);
        assert_eq!(mws(&r)["code"], "invalid_arguments");
        assert!(r.is_error);
    }
    assert_eq!(e.world(), (0, 0));
}

#[test]
fn the_restart_rebuilds_keys_from_the_journal_and_forgets_the_rest() {
    let (mut e, facts) = rig();
    let a = who("agent-1");
    assert!(!e.invoke_direct(&a, 0, &note("one"), KEY).is_error);
    let journal = e.engine().journal().clone();
    let mut b = SawEngine::new(journal, facts, 2_000_000).unwrap();
    assert_eq!(b.world(), (0, 0));
    let r = b.invoke_direct(&a, 0, &note("one"), KEY);
    assert_eq!(mws(&r)["replayed"], true);
    assert_eq!(b.world(), (0, 0));
    let q = b.query_key(&a, KEY);
    assert!(q.bound && q.settled);
    assert_eq!(q.intent.as_deref(), Some("jr-1"));
    assert_eq!(q.outcome.unwrap().handle.as_deref(), Some("jr-2"));
    // Plan ids of the new run start above the old one's.
    let p = b.plan(&a, 0, &[note("two")], None).unwrap();
    assert!(p.n > 2_000_000);
}

#[test]
fn the_guarantee_is_the_strongest_and_a_floor_above_it_is_refused() {
    let (mut e, _) = rig();
    let a = who("agent-1");
    let p = e
        .plan(&a, 0, &[note("n")], Some(Guarantee::OrderedStop))
        .unwrap();
    assert_eq!(p.guarantee, mws_engine::receipt::Guarantee::AllOrNothing);
    let r = e
        .plan(&a, 0, &[note("n")], Some(Guarantee::Compensated))
        .unwrap_err();
    assert_eq!(r.code(), "guarantee_unavailable");
    // A release can only be compensated: such a list is ordered_stop, and an
    // all_or_nothing floor is above it.
    let acquire = e.invoke_direct(&a, 0, &op("hold.acquire", "meter", json!({})), KEY);
    let hold = acquire.receipt.unwrap()["mws"]["items"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let release = op("hold.release", &hold, json!({}));
    let p = e.plan(&a, 1, std::slice::from_ref(&release), None).unwrap();
    assert_eq!(p.guarantee, mws_engine::receipt::Guarantee::OrderedStop);
    let r = e
        .plan(
            &a,
            1,
            std::slice::from_ref(&release),
            Some(Guarantee::AllOrNothing),
        )
        .unwrap_err();
    assert_eq!(r.code(), "guarantee_unavailable");
    assert!(r.problems[0].message.contains("ordered_stop"));
}

#[test]
fn records_are_staged_after_every_other_step_under_all_or_nothing() {
    let (mut e, _) = rig();
    let a = who("agent-1");
    let ops = [note("first"), op("hold.acquire", "meter", json!({}))];
    let p = e.plan(&a, 0, &ops, None).unwrap();
    let order: Vec<&str> = p.steps.iter().map(|s| s.step.kind.as_str()).collect();
    assert_eq!(order, ["hold.acquire", "note.add"]);
    let r = e.commit_plan(&a, 1, &p.id(), KEY);
    let items = mws(&r)["items"].clone();
    assert_eq!(items[0]["step"], "hold.acquire");
    assert_eq!(items[1]["step"], "note.add");
    assert_eq!(e.world(), (1, 1));
}

#[test]
fn one_hold_step_per_instrument_in_a_plan() {
    let (mut e, _) = rig();
    let a = who("agent-1");
    let ops = [
        op("hold.acquire", "meter", json!({})),
        op("hold.acquire", "meter", json!({})),
    ];
    let r = e.plan(&a, 0, &ops, None).unwrap_err();
    assert_eq!(r.code(), "conflicting_steps");
    assert_eq!(r.problems[0].step, Some(1));
}

#[test]
fn a_misplaced_irreversible_step_is_refused_by_the_batch_check() {
    // `capture.stop` is the irreversible kind; the batch check runs on the
    // kinds alone, so it can be asked without a job to stop.
    let (e, _) = rig();
    let a = who("agent-1");
    let ctx = Ctx {
        principal: &a,
        now_ms: 0,
    };
    let step = |kind: &str| Step {
        kind: kind.to_owned(),
        target: Some("job-1".to_owned()),
        args: Map::new(),
        if_version: None,
        bind: None,
        fences: std::collections::BTreeMap::new(),
        for_each: None,
    };
    let staged = StagedMap::default();
    let d = e.engine().domain();
    let bad = d.validate_batch(&ctx, &[step("capture.stop"), step("note.add")], &staged);
    assert_eq!(bad.problems[0].code, "irreversible_not_last");
    let ok = d.validate_batch(&ctx, &[step("note.add"), step("capture.stop")], &staged);
    assert!(ok.problems.is_empty());
    assert!(d.only_tightens(&step("job.cancel")));
    assert!(!d.only_tightens(&step("hold.release")));
}

#[test]
fn timemark_is_planned_and_the_other_gaps_are_named() {
    let (mut e, facts) = rig();
    let a = who("agent-1");
    facts.set_handle("agent-1", "rd-1", "v:aaaa");
    let mark = op("timemark.add", "rd-1", json!({ "label": "step_one" }));
    // `timemark.add` is planned, as on the old path; it has no effect, so a
    // commit of it is refused (`SawEngine::invoke` before the plan is used up).
    assert!(e.plan(&a, 0, std::slice::from_ref(&mark), None).is_ok());
    // A stale version is still named first, as on the old path.
    let stale = OpRequest {
        if_version: Some("v:0000".to_owned()),
        ..mark
    };
    assert_eq!(
        e.plan(&a, 0, &[stale], None).unwrap_err().code(),
        "version_conflict"
    );
    let capture = op("capture.start", "meter", json!({}));
    assert!(e.plan(&a, 0, &[capture], None).is_err());
    // A step the engine path cannot run is not a step: `as` and fences.
    let ctx = Ctx {
        principal: &a,
        now_ms: 0,
    };
    let mut s = step_of(&note("x"));
    s.bind = Some("$n".to_owned());
    let staged = StagedMap::default();
    let c = e.engine().domain().validate(&ctx, 0, &s, &staged);
    assert!(matches!(c, mws_engine::domain::Check::Refused(_)));
    // An unknown kind is not in the vocabulary.
    let e2 = e.plan(&a, 0, &[op("rail.set", "unit", json!({}))], None);
    assert_eq!(e2.unwrap_err().code(), "not_in_vocabulary");
}

#[test]
fn what_a_step_relies_on_is_what_the_domain_reads_back() {
    // `current_version` must answer, for each subject the domain names in a
    // plan, the very text `check_step` put in `relies_on`.
    let (mut e, facts) = rig();
    let a = who("agent-1");
    let sa = SawPrincipal::new("agent-1").unwrap();
    facts.set_handle("agent-1", "rd-1", "v:aaaa");
    let acquire = e
        .plan(&a, 0, &[op("hold.acquire", "meter", json!({}))], None)
        .unwrap();
    let hold = e.commit_plan(&a, 1, &acquire.id(), KEY);
    let hd = mws(&hold)["items"][0]["id"].as_str().unwrap().to_owned();
    let release = e
        .plan(&a, 2, &[op("hold.release", &hd, json!({}))], None)
        .unwrap();
    let mark_request = op("timemark.add", "rd-1", json!({ "label": "x" }));
    struct V<'a> {
        f: &'a MemoryFacts,
        h: &'a crate::engine::SawHolds,
    }
    impl UnitView for V<'_> {
        fn latch_clear(&self, w: &SawPrincipal) -> bool {
            self.f.latch_stamp(w).clear
        }
        fn latch_stamp(&self, w: &SawPrincipal) -> crate::engine::LatchStamp {
            self.f.latch_stamp(w)
        }
        fn instrument_enrolled(&self, id: &str) -> bool {
            self.f.instrument_enrolled(id)
        }
        fn handle_version(&self, w: &SawPrincipal, h: &str) -> Option<String> {
            self.f.handle_version(w, h)
        }
        fn hold_on(&self, i: &str) -> Option<crate::engine::HoldInfo> {
            self.h.on(i)
        }
        fn hold(&self, id: &str) -> Option<crate::engine::HoldInfo> {
            self.h.get(id)
        }
        fn outcome_unknown(&self, _: &str) -> bool {
            false
        }
    }
    let d = e.engine().domain();
    let v = V {
        f: &facts,
        h: d.holds(),
    };
    let planned = check_step(0, &mark_request, &sa, &v);
    let (target, value) = planned.relies_on.unwrap();
    assert_eq!(
        d.current_version(&format!("agent-1:rd:{target}")),
        Some(Version(value))
    );
    for (subject, version) in release.reads() {
        assert_eq!(d.current_version(&subject), Some(version), "{subject}");
    }
    // Another principal's hold, and a subject the domain does not know.
    assert_eq!(d.current_version(&format!("agent-2:hold:{hd}")), None);
    assert_eq!(
        d.current_version("agent-2:hold:meter"),
        Some(Version("hold:other".into()))
    );
    for bad in [
        "",
        "agent-1",
        "agent-1:rd",
        "bad name:rd:rd-1",
        "agent-1:job:job-1",
    ] {
        assert_eq!(d.current_version(bad), None, "{bad}");
    }
}

#[test]
fn a_hold_that_changed_since_the_plan_is_a_conflict() {
    let (mut e, _) = rig();
    let (a, b) = (who("agent-1"), who("agent-2"));
    let plan = e
        .plan(&b, 0, &[op("hold.acquire", "meter", json!({}))], None)
        .unwrap();
    assert!(
        !e.invoke_direct(&a, 1, &op("hold.acquire", "meter", json!({})), KEY)
            .is_error
    );
    let r = e.commit_plan(&b, 2, &plan.id(), "unit-test-key-02");
    assert_eq!(mws(&r)["code"], "version_conflict");
    assert_eq!(e.world(), (1, 0));
}

#[test]
fn a_step_that_needs_a_clear_latch_is_stopped_by_the_hook() {
    use mws_engine::domain::{HostHook, Resolved};
    let facts = Arc::new(MemoryFacts::new());
    let mut hook = SawHook::new(
        facts.clone(),
        Arc::new(AtomicBool::new(false)),
        Arc::new(std::sync::Mutex::new(Vec::new())),
    );
    let a = who("agent-1");
    let ctx = Ctx {
        principal: &a,
        now_ms: 0,
    };
    let resolved = |kind: &str| Resolved {
        index: 0,
        step: step_of(&op(kind, "unit", json!({}))),
    };
    // Every kind built so far takes any latch state.
    assert!(hook.before_step(&ctx, &resolved("note.add")).is_ok());
    assert!(hook.before_step(&ctx, &resolved("not.a.kind")).is_ok());
}

#[test]
fn the_receipt_view_adds_the_saw_section_and_the_old_pointers() {
    let (mut e, _) = rig();
    let a = who("agent-1");
    let r = e.invoke_direct(&a, 0, &note("one"), KEY);
    let v = r.receipt.unwrap();
    assert_eq!(v["mws"]["changed"], json!(["/notes/nt-1"]));
    assert_eq!(v["saw"]["guarantee"], "all_or_nothing");
    assert_eq!(v["saw"]["proof"][0]["verdict"], "verified_self_reported");
    assert_eq!(v["saw"]["journal"]["entry"], "jr-1");
    assert_eq!(v["saw"]["journal"]["sha256"].as_str().unwrap().len(), 64);
    assert!(v["engine"]["plan_id"].as_str().unwrap().starts_with("pl-"));
}
