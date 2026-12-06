//! Shared conformance checks for trait implementations (#538).
//!
//! A host calls these from its own tests against its own store, so S.A.W.'s
//! and FlynnOS's implementations are held to the same rules. Each returns
//! `Err` with a sentence naming the rule that broke.

use crate::hold::{Fence, HoldRefusal, HoldStore};
use crate::journal::{
    AtomicBatch, Expect, FenceExpect, Intent, Journal, JournalError, Mode, Outcome, Record, Seq,
};
use crate::principal::{Assurance, Principal};
use crate::version::Version;
use serde_json::json;

fn who(agent: &str, session: &str) -> Principal {
    Principal {
        agent: agent.into(),
        session: session.into(),
        assurance: Assurance::SelfAsserted,
    }
}

fn need(ok: bool, rule: &str) -> Result<(), String> {
    if ok {
        Ok(())
    } else {
        Err(rule.to_owned())
    }
}

/// Checks a [`HoldStore`] on targets whose names start with `prefix` (the
/// store must accept them as holdable and must allow a TTL of 1000 ms and at
/// least one hold per principal). `now_ms` is a starting clock value; the
/// checks move it forward from there.
///
/// Rules: another principal is refused as `locked` with `held_by`; a
/// renewal by the holder keeps its fence; fences rise after release and after
/// expiry and never repeat; a stale fence is refused even when nobody holds
/// the target; the holder with its current fence may write.
pub fn holds<H: HoldStore>(store: &mut H, prefix: &str, now_ms: u64) -> Result<(), String> {
    let a = who("conformance-a", "s1");
    let b = who("conformance-b", "s1");
    let t = format!("{prefix}1");
    let e = |r: HoldRefusal| format!("unexpected refusal {r:?}");

    let h1 = store.acquire(&a, &t, 1_000, now_ms).map_err(e)?;
    need(
        matches!(store.acquire(&b, &t, 1_000, now_ms + 1), Err(HoldRefusal::Locked { held_by: Some(ref x) }) if x == &a.agent),
        "another principal's acquire is refused as locked, naming the holder",
    )?;
    let renewed = store.acquire(&a, &t, 1_000, now_ms + 2).map_err(e)?;
    need(
        renewed.fence == h1.fence,
        "a renewal by the holder keeps its fence",
    )?;
    need(
        store.check(&a, &t, Some(h1.fence), now_ms + 3).is_ok(),
        "the holder with its current fence may write",
    )?;
    need(
        store.check(&b, &t, None, now_ms + 3).is_err(),
        "a write by another principal is refused while the hold is live",
    )?;

    store.release(&a, &h1.id, now_ms + 4).map_err(e)?;
    let h2 = store.acquire(&a, &t, 1_000, now_ms + 5).map_err(e)?;
    need(h2.fence > h1.fence, "the fence rises after a release")?;

    // Let h2 lapse.
    let later = now_ms + 5 + 1_000 + 1;
    need(
        store.check(&a, &t, Some(h2.fence), later).is_err(),
        "a lapsed lease's fence is refused even when nobody holds the target",
    )?;
    let h3 = store.acquire(&b, &t, 1_000, later).map_err(e)?;
    need(h3.fence > h2.fence, "the fence rises after an expiry")?;
    need(
        store.check(&a, &t, Some(h2.fence), later + 1).is_err(),
        "an expired holder cannot write after another takes the target",
    )?;
    Ok(())
}

/// Every record, read in pages of `page` so paging is exercised too.
fn all_records<J: Journal>(j: &J, page: usize) -> Result<Vec<Record>, String> {
    let mut out: Vec<Record> = Vec::new();
    let mut from: Seq = 0;
    loop {
        let got = j
            .records(from, page)
            .map_err(|e| format!("records failed: {e:?}"))?;
        need(got.len() <= page, "records returns at most `limit` records")?;
        let Some(last) = got.last() else { break };
        from = record_seq(last) + 1;
        out.extend(got);
    }
    let seqs: Vec<Seq> = out.iter().map(record_seq).collect();
    need(
        seqs.windows(2).all(|w| w[0] < w[1]),
        "record sequence numbers rise",
    )?;
    Ok(out)
}

fn record_seq(r: &Record) -> Seq {
    match r {
        Record::Intent(s, _) | Record::Outcome(s, _) | Record::Atomic(s, _, _, _) => *s,
    }
}

fn intent_for(p: &Principal, key: &str) -> Intent {
    Intent {
        principal: p.clone(),
        idempotency_key: key.to_owned(),
        request_digest: "conformance-digest".to_owned(),
        plan_id: None,
        steps: vec![json!({"op": "conformance"})],
        at_ms: 1,
        meta: None,
    }
}

fn outcome_for(intent: Option<Seq>) -> Outcome {
    Outcome {
        intent,
        receipt: json!({"mws": {"outcome": "applied", "changed": [], "items": []}}),
        before: vec![None],
    }
}

/// Checks an atomic [`Journal`] ([`Mode::Atomic`]) on targets whose names
/// start with `prefix`. The journal should be empty or at least free of the
/// keys `conformance-atomic-*`; `now_ms` is the clock the checks use.
///
/// The check cannot reach into your store, so you pass how to seed it:
///
/// - `set_version(journal, target, version)` makes `version` the target's
///   current version, as if something outside the journal wrote it;
/// - `take_hold(journal, principal, target, now_ms)` gives `principal` a live
///   hold on `target` (lasting well past `now_ms + 10`) and returns its
///   fence;
/// - `reopen(journal)` closes and reopens the journal in place, releasing
///   any lock before it opens again (`FileJournal::reopen`), or does nothing
///   for an in-memory journal.
///
/// Rules: a commit on a stale version is `Conflict`; on a fence held by
/// another principal, or a presented fence that is not the live hold's, is
/// `Fenced`; both leave [`Journal::records`] unchanged. A good batch appears
/// as one [`Record::Atomic`] with the versions the commit returned; sequence
/// numbers rise (they need not be contiguous); after the reopen `records`
/// returns what was committed.
///
/// # Errors
///
/// A sentence naming the rule that broke.
pub fn journal_atomic<J: Journal>(
    journal: &mut J,
    prefix: &str,
    now_ms: u64,
    mut set_version: impl FnMut(&mut J, &str, &Version),
    mut take_hold: impl FnMut(&mut J, &Principal, &str, u64) -> Fence,
    reopen: impl FnOnce(&mut J),
) -> Result<(), String> {
    need(
        journal.mode() == Mode::Atomic,
        "the journal runs in atomic mode",
    )?;
    let a = who("conformance-a", "s1");
    let b = who("conformance-b", "s1");
    let (v1, v2) = (
        Version("conformance-v1".into()),
        Version("conformance-v2".into()),
    );
    let batch =
        |p: &Principal, key: &str, t: &str, read: &Version, fence: Option<Fence>| AtomicBatch {
            intent: intent_for(p, key),
            effects: vec![vec![json!({"put": t})]],
            outcome: outcome_for(None),
            expect: Expect {
                principal: p.clone(),
                now_ms,
                versions: vec![(t.to_owned(), read.clone())],
                fences: vec![FenceExpect {
                    target: t.to_owned(),
                    presented: fence,
                    tightens: false,
                }],
            },
        };
    let before = all_records(journal, 2)?;

    // A good batch.
    let t1 = format!("{prefix}1");
    set_version(journal, &t1, &v1);
    let good = batch(&a, "conformance-atomic-1", &t1, &v1, None);
    let first = journal
        .commit_atomic(&good)
        .map_err(|e| format!("a good batch is refused: {e:?}"))?;
    let after = all_records(journal, 2)?;
    need(
        after.len() == before.len() + 1,
        "a good batch adds exactly one record",
    )?;
    need(
        matches!(after.last(), Some(Record::Atomic(s, i, _, v))
            if *s == first.seq && i == &good.intent && v == &first.versions),
        "a good batch appears as one Record::Atomic with its sequence, intent and minted versions",
    )?;
    need(
        before.last().is_none_or(|r| record_seq(r) < first.seq),
        "the batch's sequence is above every earlier one",
    )?;

    // A stale version.
    let t2 = format!("{prefix}2");
    set_version(journal, &t2, &v2);
    need(
        matches!(
            journal.commit_atomic(&batch(&a, "conformance-atomic-2", &t2, &v1, None)),
            Err(JournalError::Conflict { .. })
        ),
        "a commit on a stale version is refused as Conflict",
    )?;
    need(
        all_records(journal, 2)? == after,
        "a Conflict leaves records unchanged",
    )?;

    // A fence held by another principal, then a stale fence.
    let t3 = format!("{prefix}3");
    set_version(journal, &t3, &v1);
    let theirs = take_hold(journal, &b, &t3, now_ms);
    need(
        matches!(
            journal.commit_atomic(&batch(&a, "conformance-atomic-3", &t3, &v1, None)),
            Err(JournalError::Fenced { .. })
        ),
        "a commit on a target held by another principal is refused as Fenced",
    )?;
    need(
        matches!(
            journal.commit_atomic(&batch(
                &a,
                "conformance-atomic-4",
                &t3,
                &v1,
                Some(Fence(theirs.0 + 1_000))
            )),
            Err(JournalError::Fenced { .. })
        ),
        "a commit presenting a fence that is not the live hold's is refused as Fenced",
    )?;
    need(
        all_records(journal, 2)? == after,
        "a Fenced refusal leaves records unchanged",
    )?;

    // The holder with its own fence lands, and the sequence rises.
    let t4 = format!("{prefix}4");
    set_version(journal, &t4, &v1);
    let mine = take_hold(journal, &a, &t4, now_ms);
    let second = journal
        .commit_atomic(&batch(&a, "conformance-atomic-5", &t4, &v1, Some(mine)))
        .map_err(|e| format!("the holder's batch with its own fence is refused: {e:?}"))?;
    need(
        second.seq > first.seq,
        "sequence numbers rise across commits",
    )?;

    // Reopen.
    let committed = all_records(journal, 2)?;
    need(
        committed.len() == before.len() + 2,
        "two good batches are two records",
    )?;
    reopen(journal);
    need(
        all_records(journal, 3)? == committed,
        "after a reopen records returns what was committed",
    )?;
    Ok(())
}

/// Checks an ordered [`Journal`] ([`Mode::Ordered`]). The journal should be
/// free of the keys `conformance-ordered-*`. `reopen(journal)` closes and
/// reopens it in place (or does nothing for an in-memory journal).
///
/// Rules: an intent is listed by [`Journal::unsettled`] until its outcome is
/// appended and not after; the outcome's sequence is above its intent's;
/// [`Journal::records`] returns intent then outcome in order and pages with
/// `limit`; after the reopen the records and the unsettled intents are the
/// same.
///
/// # Errors
///
/// A sentence naming the rule that broke.
pub fn journal_ordered<J: Journal>(
    journal: &mut J,
    reopen: impl FnOnce(&mut J),
) -> Result<(), String> {
    need(
        journal.mode() == Mode::Ordered,
        "the journal runs in ordered mode",
    )?;
    let a = who("conformance-a", "s1");
    let e = |e: JournalError| format!("unexpected journal error {e:?}");
    let before = all_records(journal, 1)?;
    let open_before = journal.unsettled().map_err(e)?.len();

    let one = intent_for(&a, "conformance-ordered-1");
    let s1 = journal.append_intent(&one).map_err(e)?;
    need(
        journal
            .unsettled()
            .map_err(e)?
            .iter()
            .any(|(s, i)| *s == s1 && i == &one),
        "an intent with no outcome is listed as unsettled",
    )?;
    let o1 = outcome_for(Some(s1));
    let s2 = journal.append_outcome(&o1).map_err(e)?;
    need(s2 > s1, "an outcome's sequence is above its intent's")?;
    need(
        journal
            .unsettled()
            .map_err(e)?
            .iter()
            .all(|(s, _)| *s != s1),
        "an intent is not unsettled after its outcome",
    )?;
    let two = intent_for(&a, "conformance-ordered-2");
    let s3 = journal.append_intent(&two).map_err(e)?;
    need(s3 > s2, "sequence numbers rise across appends")?;

    let check = |j: &J| -> Result<Vec<Record>, String> {
        let all = all_records(j, 1)?;
        let new = &all[before.len().min(all.len())..];
        need(
            matches!(new, [Record::Intent(x, i1), Record::Outcome(y, out), Record::Intent(z, i2)]
                if (*x, *y, *z) == (s1, s2, s3) && i1 == &one && out == &o1 && i2 == &two),
            "records returns intent, outcome, intent in order, paging one at a time",
        )?;
        need(
            j.unsettled().map_err(e)?.len() == open_before + 1,
            "only the intent without an outcome is unsettled",
        )?;
        Ok(all)
    };
    let committed = check(journal)?;
    reopen(journal);
    need(
        check(journal)? == committed,
        "after a reopen the records and the unsettled intents are the same",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::hold::MemoryHolds;

    use crate::file_journal::FileJournal;
    use crate::hold::HoldStore;
    use crate::memory_journal::MemoryJournal;

    #[test]
    fn memory_atomic_journal_conforms() {
        let mut j = MemoryJournal::atomic();
        super::journal_atomic(
            &mut j,
            "T-",
            10,
            |j, t, v| j.set_version(t, v.clone()),
            |j, who, t, now| j.holds_mut().acquire(who, t, 1_000, now).unwrap().fence,
            |_| {},
        )
        .unwrap();
    }

    #[test]
    fn memory_ordered_journal_conforms() {
        let mut j = MemoryJournal::ordered();
        super::journal_ordered(&mut j, |_| {}).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn file_journal_conforms_to_the_ordered_check() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!("mws-conformance-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        }
        let me = std::fs::metadata(&dir).unwrap().uid();
        let mut j = FileJournal::open(&dir, me).unwrap();
        let r = super::journal_ordered(&mut j, |j| {
            j.reopen(me).unwrap();
        });
        let _ = std::fs::remove_dir_all(&dir);
        r.unwrap();
    }

    #[test]
    fn memory_holds_conform() {
        let mut s = MemoryHolds::new(900_000, 4);
        super::holds(&mut s, "T-", 10).unwrap();
    }
}
