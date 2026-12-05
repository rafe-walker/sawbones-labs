//! Shared conformance checks for trait implementations (#538).
//!
//! A host calls these from its own tests against its own store, so S.A.W.'s
//! and FlynnOS's implementations are held to the same rules. Each returns
//! `Err` with a sentence naming the rule that broke.

use crate::hold::{HoldRefusal, HoldStore};
use crate::principal::{Assurance, Principal};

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

#[cfg(test)]
mod tests {
    use crate::hold::MemoryHolds;

    #[test]
    fn memory_holds_conform() {
        let mut s = MemoryHolds::new(900_000, 4);
        super::holds(&mut s, "T-", 10).unwrap();
    }
}
