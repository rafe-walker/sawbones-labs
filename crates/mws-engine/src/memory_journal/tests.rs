//! Tests of the in-memory journal: both modes, and the atomic checks.

use super::*;
use crate::hold::{Fence, HoldStore};
use crate::journal::{Expect, FenceExpect};
use crate::principal::{Assurance, Principal};
use serde_json::json;

fn who(agent: &str, session: &str) -> Principal {
    Principal {
        agent: agent.into(),
        session: session.into(),
        assurance: Assurance::SelfAsserted,
    }
}

fn intent(p: &Principal, key: &str, digest: &str) -> Intent {
    Intent {
        principal: p.clone(),
        idempotency_key: key.into(),
        request_digest: digest.into(),
        plan_id: None,
        steps: vec![json!({"op": "set"})],
        at_ms: 10,
        meta: None,
    }
}

fn receipt() -> serde_json::Value {
    json!({"mws": {"outcome": "applied", "changed": ["/x"], "items": []}})
}

fn batch(p: &Principal, key: &str, expect: Expect) -> AtomicBatch {
    AtomicBatch {
        intent: intent(p, key, "d1"),
        effects: vec![vec![json!({"put": "x"})]],
        outcome: Outcome {
            intent: None,
            receipt: receipt(),
            before: vec![Some(json!(0))],
        },
        expect,
    }
}

fn expect(p: &Principal, versions: &[(&str, &str)], fences: &[(&str, Option<Fence>)]) -> Expect {
    Expect {
        principal: p.clone(),
        now_ms: 10,
        versions: versions
            .iter()
            .map(|(t, v)| ((*t).to_owned(), Version((*v).to_owned())))
            .collect(),
        fences: fences
            .iter()
            .map(|(t, f)| FenceExpect {
                target: (*t).to_owned(),
                presented: *f,
                tightens: false,
            })
            .collect(),
    }
}

#[test]
fn the_constructor_picks_the_mode_and_the_other_mode_is_wrong() {
    let p = who("a", "s");
    let mut o = MemoryJournal::ordered();
    assert_eq!(o.mode(), Mode::Ordered);
    assert_eq!(
        o.commit_atomic(&batch(&p, "key-wrong-1", expect(&p, &[], &[]))),
        Err(JournalError::WrongMode)
    );
    let mut a = MemoryJournal::atomic();
    assert_eq!(a.mode(), Mode::Atomic);
    assert_eq!(
        a.append_intent(&intent(&p, "key-wrong-2", "d1")),
        Err(JournalError::WrongMode)
    );
    assert_eq!(
        a.append_outcome(&Outcome {
            intent: Some(1),
            receipt: receipt(),
            before: Vec::new()
        }),
        Err(JournalError::WrongMode)
    );
    assert!(a.records(1, 10).unwrap().is_empty());
}

#[test]
fn ordered_mode_lists_unsettled_intents_until_their_outcome() {
    let p = who("a", "s");
    let mut j = MemoryJournal::ordered();
    let s = j.append_intent(&intent(&p, "key-ord-0001", "d1")).unwrap();
    assert_eq!(s, 1);
    assert_eq!(j.unsettled().unwrap().len(), 1);
    // The same key is refused while the intent is open.
    assert!(j.append_intent(&intent(&p, "key-ord-0001", "d1")).is_err());
    let o = Outcome {
        intent: Some(s),
        receipt: receipt(),
        before: Vec::new(),
    };
    assert_eq!(j.append_outcome(&o).unwrap(), 2);
    assert!(j.unsettled().unwrap().is_empty());
    assert!(j.append_outcome(&o).is_err(), "no open intent");
    assert_eq!(j.records(2, 10).unwrap().len(), 1);
}

#[test]
fn an_atomic_commit_lands_whole_and_mints_versions() {
    let p = who("a", "s");
    let mut j = MemoryJournal::atomic();
    j.set_version("t1", Version("v0".into()));
    let b = batch(
        &p,
        "key-atom-0001",
        expect(&p, &[("t1", "v0")], &[("t1", None), ("t2", None)]),
    );
    let r = j.commit_atomic(&b).unwrap();
    assert_eq!(r.seq, 1);
    assert_eq!(r.versions.len(), 2);
    assert_eq!(j.version("t1"), Some(&r.versions[0].1));
    assert_ne!(j.version("t1"), Some(&Version("v0".into())));
    assert_eq!(j.effects_of(1).unwrap().len(), 1);
    assert!(j.unsettled().unwrap().is_empty());
    let recs = j.records(1, 10).unwrap();
    assert!(matches!(&recs[0], Record::Atomic(1, i, o, v)
        if i.idempotency_key == "key-atom-0001" && o.intent.is_none() && *v == r.versions));
    // A second commit on t1 with the version it minted goes through, and
    // mints a different one.
    let p2 = who("b", "s");
    let again = batch(
        &p2,
        "key-atom-0002",
        expect(&p2, &[("t1", &r.versions[0].1 .0)], &[("t1", None)]),
    );
    let r2 = j.commit_atomic(&again).unwrap();
    assert_ne!(r2.versions[0].1, r.versions[0].1);
}

#[test]
fn a_changed_version_is_refused_as_a_conflict_and_nothing_lands() {
    let p = who("a", "s");
    let mut j = MemoryJournal::atomic();
    j.set_version("t1", Version("v1".into()));
    j.set_version("t2", Version("v7".into()));
    let b = batch(
        &p,
        "key-conf-0001",
        expect(
            &p,
            &[("t1", "v1"), ("t2", "v2")],
            &[("t1", None), ("t2", None)],
        ),
    );
    assert_eq!(
        j.commit_atomic(&b),
        Err(JournalError::Conflict {
            target: "t2".into(),
            current: Some(Version("v7".into())),
            changed_by: None
        })
    );
    // All or nothing: no record, no effect, no new version, the key is free.
    assert!(j.records(1, 10).unwrap().is_empty());
    assert!(j.effects_of(1).is_none());
    assert_eq!(j.version("t1"), Some(&Version("v1".into())));
    assert_eq!(j.version("t2"), Some(&Version("v7".into())));
    assert!(j.idempotency().is_empty());
    // A target the plan read that does not exist is a conflict too.
    let missing = batch(&p, "key-conf-0002", expect(&p, &[("gone", "v1")], &[]));
    assert!(matches!(
        j.commit_atomic(&missing),
        Err(JournalError::Conflict { current: None, .. })
    ));
}

#[test]
fn a_stale_or_foreign_fence_is_refused_and_a_current_one_passes() {
    let a = who("agent-a", "s1");
    let b = who("agent-b", "s1");
    let mut j = MemoryJournal::atomic();
    // A takes t1 (fence 1) for 50 ms from 0.
    let first = j.holds_mut().acquire(&a, "t1", 50, 0).unwrap();
    assert_eq!(first.fence, Fence(1));

    // While A's hold is live, B may not write t1, with or without a fence.
    for presented in [None, Some(Fence(1))] {
        let r = j.commit_atomic(&batch(
            &b,
            "key-fence-b1",
            expect(&b, &[], &[("t1", presented)]),
        ));
        assert_eq!(
            r,
            Err(JournalError::Fenced {
                target: "t1".into(),
                held_by: Some("agent-a".into())
            })
        );
    }
    // The same agent under another session label is another principal for
    // holds.
    let a2 = who("agent-a", "s2");
    assert!(matches!(
        j.commit_atomic(&batch(
            &a2,
            "key-fence-a2",
            expect(&a2, &[], &[("t1", None)])
        )),
        Err(JournalError::Fenced { .. })
    ));
    // A with its current fence passes.
    j.commit_atomic(&batch(
        &a,
        "key-fence-a1",
        expect(&a, &[], &[("t1", Some(Fence(1)))]),
    ))
    .unwrap();

    // A's hold lapses at 50; B takes t1 at 60 (fence 2).
    let second = j.holds_mut().acquire(&b, "t1", 50, 60).unwrap();
    assert_eq!(second.fence, Fence(2));
    // A, late, presents fence 1 at now=100: refused, B holds it.
    let mut late = expect(&a, &[], &[("t1", Some(Fence(1)))]);
    late.now_ms = 100;
    assert_eq!(
        j.commit_atomic(&batch(&a, "key-fence-a3", late)),
        Err(JournalError::Fenced {
            target: "t1".into(),
            held_by: Some("agent-b".into())
        })
    );
    // Both lapsed (now=500): a presented fence is refused with nobody
    // holding; without a fence the write is free.
    let mut lapsed = expect(&a, &[], &[("t1", Some(Fence(1)))]);
    lapsed.now_ms = 500;
    assert_eq!(
        j.commit_atomic(&batch(&a, "key-fence-a4", lapsed)),
        Err(JournalError::Fenced {
            target: "t1".into(),
            held_by: None
        })
    );
    let mut free = expect(&a, &[], &[("t1", None)]);
    free.now_ms = 500;
    j.commit_atomic(&batch(&a, "key-fence-a5", free)).unwrap();
    // The refusals left nothing behind: two commits landed.
    assert_eq!(j.records(1, 10).unwrap().len(), 2);
}

#[test]
fn one_bad_target_keeps_the_whole_batch_out() {
    let a = who("agent-a", "s1");
    let b = who("agent-b", "s1");
    let mut j = MemoryJournal::atomic();
    j.holds_mut().acquire(&b, "t3", 1_000, 0).unwrap();
    j.set_version("t1", Version("v1".into()));
    let bad = batch(
        &a,
        "key-allnone-1",
        expect(
            &a,
            &[("t1", "v1")],
            &[("t1", None), ("t2", None), ("t3", None)],
        ),
    );
    assert!(matches!(
        j.commit_atomic(&bad),
        Err(JournalError::Fenced { .. })
    ));
    assert!(j.records(1, 10).unwrap().is_empty());
    assert_eq!(j.version("t1"), Some(&Version("v1".into())));
    assert_eq!(j.version("t2"), None, "no version was minted");
    assert!(j.idempotency().is_empty(), "the key was not bound");
    // The same key and request go through once t3 is dropped.
    let ok = batch(
        &a,
        "key-allnone-1",
        expect(&a, &[("t1", "v1")], &[("t1", None), ("t2", None)]),
    );
    assert!(j.commit_atomic(&ok).is_ok());
}

#[test]
fn a_bound_key_cannot_land_a_second_atomic_batch() {
    let a = who("agent-a", "s1");
    let mut j = MemoryJournal::atomic();
    let b = batch(&a, "key-twice-001", expect(&a, &[], &[("t1", None)]));
    j.commit_atomic(&b).unwrap();
    // Same agent, new session, same key: refused, however it is asked.
    let a2 = who("agent-a", "s2");
    let retry = batch(&a2, "key-twice-001", expect(&a2, &[], &[("t1", None)]));
    assert!(matches!(
        j.commit_atomic(&retry),
        Err(JournalError::Invalid(_))
    ));
    assert_eq!(j.records(1, 10).unwrap().len(), 1);
}

#[test]
fn fences_checked_for_one_principal_cannot_be_written_for_another() {
    let mut j = MemoryJournal::atomic();
    let a = who("a", "s1");
    let b = who("b", "s1");
    let mut bad = batch(&a, "k-mixed", expect(&b, &[], &[]));
    bad.intent.principal = a.clone();
    assert!(matches!(
        j.commit_atomic(&bad),
        Err(JournalError::Invalid(_))
    ));
    assert!(j.records(1, 100).unwrap().is_empty());
}
