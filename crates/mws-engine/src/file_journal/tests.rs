//! Unit tests of the file journal: the chain, torn tails, damage, the head
//! mirror, poisoning, unsettled intents, the fence and the key index. Every
//! value is synthetic.

use super::*;
use crate::idempotency::{IdempotencyIndex, KeyStatus};
use crate::principal::{Assurance, Principal};
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mws-file-journal-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn me(dir: &Path) -> u32 {
    fs::metadata(dir).unwrap().uid()
}

fn open(dir: &Path) -> FileJournal {
    FileJournal::open(dir, me(dir)).unwrap()
}

fn open_err(dir: &Path) -> FileJournalError {
    FileJournal::open(dir, me(dir)).unwrap_err()
}

fn who(agent: &str, session: &str) -> Principal {
    Principal {
        agent: agent.into(),
        session: session.into(),
        assurance: Assurance::SelfAsserted,
    }
}

fn intent(key: &str, digest: &str) -> Intent {
    Intent {
        principal: who("agent-1", "s1"),
        idempotency_key: key.into(),
        request_digest: digest.into(),
        plan_id: Some("plan-1".into()),
        steps: vec![
            json!({"op": "set", "target": "a"}),
            json!({"op": "set", "target": "b"}),
        ],
        at_ms: 1_000,
        meta: None,
    }
}

fn applied(seq: Seq) -> Outcome {
    Outcome {
        intent: Some(seq),
        receipt: json!({"mws": {"outcome": "applied", "changed": ["/a"], "items": []}}),
        before: vec![Some(json!(1)), None],
    }
}

fn refused(seq: Seq) -> Outcome {
    Outcome {
        intent: Some(seq),
        receipt: json!({"mws": {"outcome": "not_applied", "changed": [], "items": []}}),
        before: vec![None, None],
    }
}

fn rolled_back(seq: Seq) -> Outcome {
    Outcome {
        intent: Some(seq),
        receipt: json!({"mws": {"outcome": "not_applied", "changed": [],
            "items": [{"outcome": "not_applied", "code": "rolled_back"}]}}),
        before: vec![Some(json!(1)), None],
    }
}

fn journal_bytes(dir: &Path) -> Vec<u8> {
    fs::read(dir.join(JOURNAL_DIR).join(JOURNAL_FILE)).unwrap()
}

fn write_journal(dir: &Path, bytes: &[u8]) {
    fs::write(dir.join(JOURNAL_DIR).join(JOURNAL_FILE), bytes).unwrap();
}

/// One settled request (two entries).
fn settle_one(j: &mut FileJournal, key: &str) {
    let s = j.write_intent(&intent(key, "d1")).unwrap();
    j.write_outcome(&applied(s)).unwrap();
}

#[test]
fn an_intent_and_its_outcome_survive_a_restart() {
    let dir = scratch("roundtrip");
    let want = {
        let mut j = open(&dir);
        assert_eq!(j.mode(), Mode::Ordered);
        let s = j.append_intent(&intent("key-roundtrip", "d1")).unwrap();
        assert_eq!(s, 1);
        assert_eq!(j.unsettled().unwrap().len(), 1);
        let o = j.append_outcome(&applied(1)).unwrap();
        assert_eq!(o, 2);
        assert!(j.unsettled().unwrap().is_empty());
        j.records(1, 10).unwrap()
    };
    assert_eq!(want.len(), 2);
    assert!(matches!(&want[0], Record::Intent(1, i) if i.principal.session == "s1"));
    assert!(
        matches!(&want[1], Record::Outcome(2, o) if o.intent == Some(1) && o.before.len() == 2)
    );
    let j = open(&dir);
    assert_eq!(j.len(), 2);
    assert_eq!(j.records(1, 10).unwrap(), want);
    assert!(j.unsettled().unwrap().is_empty());
    assert_eq!(j.stats().torn_bytes, 0);
    assert!(!j.stats().mirror_lagged);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn records_page_from_a_sequence() {
    let dir = scratch("paging");
    let mut j = open(&dir);
    for k in 0..5 {
        settle_one(&mut j, &format!("key-paging-{k}"));
    }
    assert_eq!(j.len(), 10);
    let mut seen = Vec::new();
    let mut from = 1;
    loop {
        let page = j.records(from, 3).unwrap();
        let Some(last) = page.last() else { break };
        let seq = match last {
            Record::Intent(s, _) | Record::Outcome(s, _) | Record::Atomic(s, ..) => *s,
        };
        from = seq + 1;
        seen.extend(page);
    }
    assert_eq!(seen.len(), 10);
    assert_eq!(
        j.records(0, 2).unwrap().len(),
        2,
        "from 0 reads from the start"
    );
    assert!(j.records(11, 5).unwrap().is_empty());
    assert!(j.records(1, 0).unwrap().is_empty());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_intent_with_no_outcome_is_unsettled_after_a_restart_never_failed() {
    let dir = scratch("unsettled");
    {
        let mut j = open(&dir);
        j.append_intent(&intent("key-unsettled", "d1")).unwrap();
        // The process dies here: no outcome.
    }
    let mut j = open(&dir);
    let u = j.unsettled().unwrap();
    assert_eq!(u.len(), 1);
    assert_eq!(u[0].0, 1);
    assert_eq!(u[0].1.idempotency_key, "key-unsettled");
    // The same key cannot be bound again while it is unsettled.
    assert_eq!(
        j.write_intent(&intent("key-unsettled", "d1")).unwrap_err(),
        FileJournalError::KeyInFlight
    );
    // The restart settles it.
    j.append_outcome(&applied(1)).unwrap();
    assert!(j.unsettled().unwrap().is_empty());
    assert_eq!(
        j.write_outcome(&applied(1)).unwrap_err(),
        FileJournalError::NoOpenIntent
    );
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_outcome_with_no_open_intent_is_refused_and_does_not_poison() {
    let dir = scratch("no-open");
    let mut j = open(&dir);
    assert_eq!(
        j.write_outcome(&applied(1)).unwrap_err(),
        FileJournalError::NoOpenIntent
    );
    let mut none = applied(1);
    none.intent = None;
    assert_eq!(
        j.write_outcome(&none).unwrap_err(),
        FileJournalError::NoOpenIntent
    );
    assert!(!j.is_poisoned());
    assert!(j.is_empty());
    // Through the trait it is a JournalError, never a panic.
    assert!(matches!(
        j.append_outcome(&applied(9)),
        Err(JournalError::Invalid(_))
    ));
    // Atomic commits are not this journal's mode.
    let batch = crate::journal::AtomicBatch {
        intent: intent("key-atomic-no", "d1"),
        effects: Vec::new(),
        outcome: Outcome {
            intent: None,
            receipt: Value::Null,
            before: Vec::new(),
        },
        expect: crate::journal::Expect {
            principal: who("agent-1", "s1"),
            now_ms: 0,
            versions: Vec::new(),
            fences: Vec::new(),
        },
    };
    assert_eq!(
        j.commit_atomic(&batch).unwrap_err(),
        JournalError::WrongMode
    );
    assert!(j.is_empty());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_write_cut_at_any_byte_reopens_with_the_tail_cut_and_the_intent_gone() {
    let dir = scratch("cut");
    {
        let mut j = open(&dir);
        settle_one(&mut j, "key-first-1");
    }
    let good = journal_bytes(&dir);
    let mirror = fs::read(dir.join(MIRROR_FILE)).unwrap();
    {
        let mut j = open(&dir);
        j.write_intent(&intent("key-second", "d1")).unwrap();
    }
    let full = journal_bytes(&dir);
    for cut in good.len()..full.len() {
        write_journal(&dir, &full[..cut]);
        // The mirror as it was before the cut-off line was synced.
        fs::write(dir.join(MIRROR_FILE), &mirror).unwrap();
        let j = open(&dir);
        assert_eq!(j.len(), 2, "cut at {cut}");
        assert_eq!(j.stats().torn_bytes, (cut - good.len()) as u64);
        assert!(
            j.unsettled().unwrap().is_empty(),
            "a torn intent never happened"
        );
        drop(j);
        assert_eq!(journal_bytes(&dir), good, "the tail is cut on disk");
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_zero_filled_tail_is_torn_but_other_damage_refuses_the_journal() {
    let dir = scratch("damage");
    {
        let mut j = open(&dir);
        settle_one(&mut j, "key-damage-1");
        settle_one(&mut j, "key-damage-2");
    }
    let good = journal_bytes(&dir);
    let mut zeros = good.clone();
    zeros.extend_from_slice(&[0u8; 300]);
    write_journal(&dir, &zeros);
    let j = open(&dir);
    assert_eq!(j.stats().torn_bytes, 300);
    drop(j);

    // A flipped byte in the first line's JSON: the chain breaks there.
    let mut flipped = good.clone();
    let i = flipped.iter().position(|b| *b == b'{').unwrap() + 3;
    flipped[i] ^= 0x01;
    write_journal(&dir, &flipped);
    assert_eq!(open_err(&dir), FileJournalError::Damaged(1));

    // A line dropped from the middle: the chain breaks at the next one.
    let lines: Vec<&[u8]> = good.split_inclusive(|b| *b == b'\n').collect();
    let mut dropped = Vec::new();
    for (n, l) in lines.iter().enumerate() {
        if n != 1 {
            dropped.extend_from_slice(l);
        }
    }
    write_journal(&dir, &dropped);
    assert_eq!(open_err(&dir), FileJournalError::Damaged(2));

    // Garbage after the last good line that ends in a newline is damage,
    // not a torn tail.
    let mut garbage = good.clone();
    garbage.extend_from_slice(b"not a journal line\n");
    write_journal(&dir, &garbage);
    assert!(matches!(open_err(&dir), FileJournalError::Damaged(_)));

    // Positive control.
    write_journal(&dir, &good);
    assert_eq!(open(&dir).len(), 4);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_journal_rolled_back_or_forked_against_its_mirror_is_refused() {
    let dir = scratch("mirror");
    {
        let mut j = open(&dir);
        settle_one(&mut j, "key-mirror-1");
        settle_one(&mut j, "key-mirror-2");
    }
    let good = journal_bytes(&dir);
    let lines: Vec<&[u8]> = good.split_inclusive(|b| *b == b'\n').collect();

    // An older copy of the journal (a restored card): the head went back.
    write_journal(&dir, &lines[..2].concat());
    assert_eq!(open_err(&dir), FileJournalError::HeadWentBackwards);

    // A different history of the same length: forked.
    {
        let other = scratch("mirror-other");
        let mut j = open(&other);
        settle_one(&mut j, "key-other-1");
        settle_one(&mut j, "key-other-2");
        drop(j);
        write_journal(&dir, &journal_bytes(&other));
        fs::remove_dir_all(&other).unwrap();
    }
    assert_eq!(open_err(&dir), FileJournalError::Forked);

    // The mirror removed while the journal holds more than one entry.
    write_journal(&dir, &good);
    fs::remove_file(dir.join(MIRROR_FILE)).unwrap();
    assert_eq!(open_err(&dir), FileJournalError::MirrorStale);

    // A damaged mirror.
    fs::write(dir.join(MIRROR_FILE), b"mws/journal-head/1\nx y\n").unwrap();
    fs::set_permissions(dir.join(MIRROR_FILE), fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(open_err(&dir), FileJournalError::MirrorDamaged);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_failed_write_poisons_the_journal_and_no_effect_can_follow() {
    for at in [FailAt::HalfLine, FailAt::Sync, FailAt::Mirror] {
        let dir = scratch("poison");
        {
            let mut j = open(&dir);
            j.fail_next(at);
            assert!(j.write_intent(&intent("key-poison", "d1")).is_err());
            assert!(j.is_poisoned());
            // Nothing more is written.
            assert_eq!(
                j.write_intent(&intent("key-poison-2", "d1")).unwrap_err(),
                FileJournalError::Poisoned
            );
        }
        // Reopening recovers. A half line is cut; a written but unsynced or
        // unmirrored intent is listed as unsettled (it may be on disk), and
        // the mirror lags by at most one.
        let j = open(&dir);
        match at {
            FailAt::HalfLine => {
                assert!(j.is_empty());
                assert!(j.stats().torn_bytes > 0);
            }
            FailAt::Sync | FailAt::Mirror => {
                assert_eq!(j.unsettled().unwrap().len(), 1, "{at:?}");
            }
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn a_hand_edited_line_is_damage_even_with_a_good_hash() {
    // Rebuild a valid chain around a line that parses but is not the
    // canonical form this module writes: the hash checks, the form does not.
    let dir = scratch("handedit");
    drop(open(&dir));
    let e = Entry {
        seq: 1,
        at_ms: 0,
        body: Body::Intent(intent("key-hand-edit", "d1")),
    };
    let canonical = serde_json::to_string(&e).unwrap();
    let spaced = canonical.replacen("\"seq\":1", "\"seq\": 1", 1);
    assert_ne!(canonical, spaced);
    let hash = chain(&[0u8; 32], spaced.as_bytes());
    let mut line = hex(&hash).into_bytes();
    line.push(b' ');
    line.extend_from_slice(spaced.as_bytes());
    line.push(b'\n');
    write_journal(&dir, &line);
    fs::write(dir.join(MIRROR_FILE), mirror_text(1, &hash)).unwrap();
    assert_eq!(open_err(&dir), FileJournalError::Damaged(1));
    // The canonical form of the same entry is accepted.
    let hash = chain(&[0u8; 32], canonical.as_bytes());
    let mut line = hex(&hash).into_bytes();
    line.push(b' ');
    line.extend_from_slice(canonical.as_bytes());
    line.push(b'\n');
    write_journal(&dir, &line);
    fs::write(dir.join(MIRROR_FILE), mirror_text(1, &hash)).unwrap();
    assert_eq!(open(&dir).unsettled().unwrap().len(), 1);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_key_replays_its_first_outcome_and_refuses_a_different_request() {
    let dir = scratch("idem");
    let p = who("agent-1", "s1");
    {
        let mut j = open(&dir);
        assert_eq!(
            j.idempotency().lookup(&p, "key-idem-1", "d1"),
            KeyStatus::Free
        );
        j.write_intent(&intent("key-idem-1", "d1")).unwrap();
        // In flight: the same request waits, a different one is refused.
        assert_eq!(
            j.idempotency().lookup(&p, "key-idem-1", "d1"),
            KeyStatus::InFlight { intent: 1 }
        );
        assert_eq!(
            j.idempotency().lookup(&p, "key-idem-1", "d2"),
            KeyStatus::Reused { intent: 1 }
        );
        assert_eq!(
            j.write_intent(&intent("key-idem-1", "d2")).unwrap_err(),
            FileJournalError::KeyReused
        );
        j.write_outcome(&applied(1)).unwrap();
        let KeyStatus::Replay(r) = j.idempotency().lookup(&p, "key-idem-1", "d1") else {
            panic!("settled");
        };
        assert_eq!((r.intent, r.outcome), (1, 2));
        assert_eq!(r.receipt, applied(1).receipt);
        // At most one effect: the journal will not bind the key again.
        assert_eq!(
            j.write_intent(&intent("key-idem-1", "d1")).unwrap_err(),
            FileJournalError::KeyBound
        );
        assert_eq!(
            j.write_intent(&intent("key-idem-1", "d2")).unwrap_err(),
            FileJournalError::KeyReused
        );
    }
    // The index is rebuilt from the journal at open.
    let j = open(&dir);
    assert!(matches!(
        j.idempotency().lookup(&p, "key-idem-1", "d1"),
        KeyStatus::Replay(_)
    ));
    assert_eq!(
        j.idempotency().lookup(&p, "key-idem-1", "d2"),
        KeyStatus::Reused { intent: 1 }
    );
    // Keys are per agent: another agent's use of the text is free ...
    let q = who("agent-2", "s1");
    assert_eq!(
        j.idempotency().lookup(&q, "key-idem-1", "d2"),
        KeyStatus::Free
    );
    // ... but a new session of the same agent still matches.
    let p2 = who("agent-1", "s2-after-restart");
    assert!(matches!(
        j.idempotency().lookup(&p2, "key-idem-1", "d1"),
        KeyStatus::Replay(_)
    ));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_retry_from_a_new_session_is_not_applied_twice() {
    let dir = scratch("idem-session");
    let mut j = open(&dir);
    j.write_intent(&intent("key-session-1", "d1")).unwrap();
    // The agent crashed and came back as session s2: same agent, same key.
    let mut retry = intent("key-session-1", "d1");
    retry.principal = who("agent-1", "s2");
    assert_eq!(
        j.write_intent(&retry).unwrap_err(),
        FileJournalError::KeyInFlight
    );
    j.write_outcome(&applied(1)).unwrap();
    assert_eq!(
        j.write_intent(&retry).unwrap_err(),
        FileJournalError::KeyBound
    );
    // The record keeps the first attempt's session.
    let KeyStatus::Replay(r) = j
        .idempotency()
        .lookup(&retry.principal, "key-session-1", "d1")
    else {
        panic!("settled");
    };
    assert_eq!(r.principal.session, "s1");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_refusal_before_any_effect_releases_the_key_and_an_effect_keeps_it() {
    let dir = scratch("idem-release");
    let p = who("agent-1", "s1");
    {
        let mut j = open(&dir);
        // Refused at commit, nothing done: the key is free again, for any
        // request.
        j.write_intent(&intent("key-release", "d1")).unwrap();
        j.write_outcome(&refused(1)).unwrap();
        assert_eq!(
            j.idempotency().lookup(&p, "key-release", "d2"),
            KeyStatus::Free
        );
        // Bound again to a new request; this one lands, then is put back.
        assert_eq!(j.write_intent(&intent("key-release", "d2")).unwrap(), 3);
        j.write_outcome(&rolled_back(3)).unwrap();
    }
    // Rolled back after an effect: the key stays bound, also after a restart.
    let j = open(&dir);
    assert!(matches!(
        j.idempotency().lookup(&p, "key-release", "d2"),
        KeyStatus::Replay(r) if (r.intent, r.outcome) == (3, 4)
    ));
    assert_eq!(
        j.idempotency().lookup(&p, "key-release", "d1"),
        KeyStatus::Reused { intent: 3 }
    );
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_journal_that_binds_a_held_key_twice_is_damage() {
    let dir = scratch("idem-damage");
    let a = {
        let mut j = open(&dir);
        settle_one(&mut j, "key-twice-1");
        journal_bytes(&dir)
    };
    // Append a second, validly chained intent with the same key by hand.
    let (entries, hashes, _) = parse(&a).unwrap();
    let e = Entry {
        seq: entries.len() as u64 + 1,
        at_ms: 3,
        body: Body::Intent(intent("key-twice-1", "d1")),
    };
    let json = serde_json::to_vec(&e).unwrap();
    let h = chain(hashes.last().unwrap(), &json);
    let mut bytes = a.clone();
    bytes.extend_from_slice(hex(&h).as_bytes());
    bytes.push(b' ');
    bytes.extend_from_slice(&json);
    bytes.push(b'\n');
    // The mirror is left one behind, as a crash can leave it.
    write_journal(&dir, &bytes);
    assert_eq!(open_err(&dir), FileJournalError::Damaged(3));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_index_rebuilds_from_the_journal_by_paging() {
    let dir = scratch("rebuild");
    let mut j = open(&dir);
    for k in 0..300 {
        settle_one(&mut j, &format!("key-rebuild-{k}"));
    }
    j.write_intent(&intent("key-rebuild-open", "d1")).unwrap();
    let rebuilt = IdempotencyIndex::rebuild(&j).unwrap();
    assert_eq!(rebuilt.len(), j.idempotency().len());
    assert_eq!(rebuilt.len(), 301);
    let p = who("agent-1", "s1");
    assert!(matches!(
        rebuilt.lookup(&p, "key-rebuild-299", "d1"),
        KeyStatus::Replay(_)
    ));
    assert!(matches!(
        rebuilt.lookup(&p, "key-rebuild-open", "d1"),
        KeyStatus::InFlight { .. }
    ));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_fence_refuses_a_reachable_state_directory_or_journal() {
    let dir = scratch("fence");
    let uid = me(&dir);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(open_err(&dir), FileJournalError::StateDir);
    assert!(!dir.join(JOURNAL_DIR).exists(), "nothing was created");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        FileJournal::open(&dir, uid.wrapping_add(1)).unwrap_err(),
        FileJournalError::StateDir
    );
    // Positive control: 0700 directory, 0600 file and mirror.
    drop(open(&dir));
    let d = fs::metadata(dir.join(JOURNAL_DIR)).unwrap();
    assert_eq!(d.permissions().mode() & 0o777, 0o700);
    let f = fs::metadata(dir.join(JOURNAL_DIR).join(JOURNAL_FILE)).unwrap();
    assert_eq!(f.permissions().mode() & 0o777, 0o600);
    let m = fs::metadata(dir.join(MIRROR_FILE)).unwrap();
    assert_eq!(m.permissions().mode() & 0o777, 0o600);
    // A journal file readable by others.
    let jf = dir.join(JOURNAL_DIR).join(JOURNAL_FILE);
    fs::set_permissions(&jf, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(FileJournal::open(&dir, uid).is_err());
    fs::set_permissions(&jf, fs::Permissions::from_mode(0o600)).unwrap();
    // A link in place of the journal file.
    let target = dir.join("elsewhere");
    fs::write(&target, b"").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    fs::remove_file(&jf).unwrap();
    std::os::unix::fs::symlink(&target, &jf).unwrap();
    assert!(FileJournal::open(&dir, uid).is_err());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_second_open_of_a_held_journal_is_locked_out() {
    let dir = scratch("lock");
    let mut first = open(&dir);
    first.write_intent(&intent("key-lock-1", "d1")).unwrap();
    let bytes = journal_bytes(&dir);
    let mirror = fs::read(dir.join(MIRROR_FILE)).unwrap();
    assert_eq!(open_err(&dir), FileJournalError::Locked);
    // The file and the mirror were not touched.
    assert_eq!(journal_bytes(&dir), bytes);
    assert_eq!(fs::read(dir.join(MIRROR_FILE)).unwrap(), mirror);
    // The first journal still works.
    first.write_outcome(&applied(1)).unwrap();
    drop(first);
    // Once it is dropped the lock is free.
    assert_eq!(open(&dir).len(), 2);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn entry_hash_matches_the_chain_before_and_after_a_reopen() {
    let dir = scratch("entryhash");
    let mut expected = Vec::new();
    {
        let mut j = open(&dir);
        assert_eq!(j.entry_hash(1), None);
        settle_one(&mut j, "key-hash-0001");
        for seq in 1..=2 {
            expected.push(j.entry_hash(seq).unwrap());
        }
        assert_eq!(j.head(), (2, expected[1]));
    }
    let mut j = open(&dir);
    settle_one(&mut j, "key-hash-0002");
    assert_eq!(j.entry_hash(0), None);
    assert_eq!(j.entry_hash(5), None);
    // What the chain check computes, from the file's own JSON, and what the
    // line starts with.
    let bytes = journal_bytes(&dir);
    let mut prev = [0u8; 32];
    for (i, line) in bytes
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .enumerate()
    {
        let h = chain(&prev, &line[65..]);
        assert_eq!(j.entry_hash(i as u64 + 1), Some(h), "entry {}", i + 1);
        assert_eq!(&line[..64], hex(&h).as_bytes());
        prev = h;
    }
    assert_eq!(j.entry_hash(1), Some(expected[0]));
    assert_eq!(j.entry_hash(2), Some(expected[1]));
    assert_eq!(j.head(), (4, j.entry_hash(4).unwrap()));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn regression_474_a_missing_mirror_is_refused_once_the_journal_has_an_entry() {
    let dir = scratch("474");
    {
        let mut j = open(&dir);
        j.write_intent(&intent("key-474-one", "d1")).unwrap();
    }
    // Exactly one entry, mirror deleted: this used to be accepted.
    fs::remove_file(dir.join(MIRROR_FILE)).unwrap();
    assert_eq!(open_err(&dir), FileJournalError::MirrorStale);
    fs::remove_dir_all(&dir).unwrap();

    // An empty journal with no mirror (a crash between creating the file and
    // writing the mirror) still opens, and writes the mirror.
    let dir = scratch("474-empty");
    drop(open(&dir));
    fs::remove_file(dir.join(MIRROR_FILE)).unwrap();
    let j = open(&dir);
    assert!(j.is_empty());
    assert!(dir.join(MIRROR_FILE).exists());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn regression_475_a_poisoned_journal_is_one_unavailable_error() {
    let dir = scratch("475");
    let mut j = open(&dir);
    j.fail_next(FailAt::Sync);
    let err = j.write_intent(&intent("key-475-a", "d1")).unwrap_err();
    assert!(err.is_unavailable());
    assert_eq!(err.refusal_code(), Some(JOURNAL_UNAVAILABLE));
    assert!(j.is_poisoned());
    // Every later write answers Poisoned, which is the same one code, and
    // through the trait the one `Unavailable` error.
    let err = j.write_intent(&intent("key-475-b", "d1")).unwrap_err();
    assert_eq!(err, FileJournalError::Poisoned);
    assert_eq!(err.refusal_code(), Some("journal_unavailable"));
    assert!(matches!(
        j.append_intent(&intent("key-475-c", "d1")),
        Err(JournalError::Unavailable(m)) if m == FileJournalError::Poisoned.to_string()
    ));
    assert!(matches!(
        FileJournal::open(&dir, me(&dir)),
        Err(FileJournalError::Locked)
    ));
    drop(j);
    // A caller's own fault is not "unavailable".
    assert!(!FileJournalError::KeyReused.is_unavailable());
    assert!(!FileJournalError::NoOpenIntent.is_unavailable());
    assert!(!FileJournalError::TooLong.is_unavailable());
    assert!(FileJournalError::Locked.is_unavailable());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_write_of_unknown_durability_is_unknown_through_the_trait() {
    let dir = scratch("unknown");
    let mut j = open(&dir);
    j.fail_next(FailAt::Sync);
    assert!(matches!(
        j.append_intent(&intent("key-unknown", "d1")),
        Err(JournalError::Unknown(_))
    ));
    assert!(j.is_poisoned());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_entry_longer_than_the_limit_is_refused_and_nothing_is_written() {
    let dir = scratch("toolong");
    let mut j = open(&dir);
    let mut big = intent("key-toolong", "d1");
    big.steps = vec![json!("x".repeat(MAX_LINE))];
    assert_eq!(j.write_intent(&big).unwrap_err(), FileJournalError::TooLong);
    assert!(!j.is_poisoned());
    assert!(j.is_empty());
    // A plan of 100 steps is nowhere near the limit.
    let mut wide = intent("key-wide-1", "d1");
    wide.steps = (0..100)
        .map(|i| json!({"op": "set", "target": format!("t{i}")}))
        .collect();
    j.write_intent(&wide).unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_malformed_intent_is_refused_and_nothing_is_written() {
    let dir = scratch("badintent");
    let mut j = open(&dir);
    let mut none = intent("key-none", "d1");
    none.steps.clear();
    assert!(matches!(
        j.write_intent(&none),
        Err(FileJournalError::BadIntent(_))
    ));
    let empty_key = intent("", "d1");
    assert!(matches!(
        j.write_intent(&empty_key),
        Err(FileJournalError::BadIntent(_))
    ));
    let long_key = intent(&"k".repeat(MAX_FIELD + 1), "d1");
    assert!(matches!(
        j.write_intent(&long_key),
        Err(FileJournalError::BadIntent(_))
    ));
    assert!(!FileJournalError::BadIntent("x").is_unavailable());
    assert!(!j.is_poisoned());
    assert!(j.is_empty());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn intent_meta_is_optional_carried_and_leaves_the_bytes_alone() {
    // Absent: not written, so an old line and a new one without meta are the
    // same bytes, and older lines still parse.
    let plain = intent("key-meta-00001", "d1");
    assert!(plain.meta.is_none());
    let v = serde_json::to_value(&plain).unwrap();
    assert!(v.get("meta").is_none(), "{v}");
    let back: Intent = serde_json::from_value(v).unwrap();
    assert_eq!(back, plain);

    // Present: written, read back, in the key index's records, across reopen.
    let dir = scratch("meta");
    let mut j = open(&dir);
    let mut with = intent("key-meta-00002", "d2");
    with.meta = Some(json!({"latch": {"gen": 4}}));
    let seq = j.append_intent(&with).unwrap();
    let h = j.entry_hash_hex(seq).unwrap();
    assert_eq!(h.len(), 64);
    assert_eq!(j.entry_hash_hex(seq + 1), None);
    drop(j);
    let j = open(&dir);
    assert_eq!(j.entry_hash_hex(seq).unwrap(), h);
    let got = j.unsettled().unwrap();
    assert_eq!(got[0].1.meta, with.meta);
    assert!(matches!(&j.records(1, 10).unwrap()[0], Record::Intent(_, i) if i.meta == with.meta));
    let _ = fs::remove_dir_all(&dir);
}
