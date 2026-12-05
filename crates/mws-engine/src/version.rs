//! Versions (#538).
//!
//! A [`Version`] is opaque to the engine: it compares two of them and echoes
//! them, nothing else. The domain supplies them
//! ([`crate::domain::Domain::current_version`]). FlynnOS returns its ledger's
//! per-item counter; S.A.W. uses the minted `v:`/`pv:` tokens, which live here
//! as an optional helper ([`VersionLedger`], [`MemoryLedger`], [`mint`]).
//!
//! ## Minted tokens
//!
//! A minted token is `v:` (a complete read) or `pv:` (a projected or cut
//! read) and 16 hexadecimal characters: a hash of the subject's name, the
//! ledger's epoch, a *generation* and the content digest. The generation
//! rises each time the subject's content differs from what was last seen, so
//! a token never comes back after A, B, A. The ledger that counts generations
//! is the [`VersionLedger`] seam: [`MemoryLedger`] keeps them in memory (they
//! start again at a restart, which is why the epoch is hashed in), and a
//! persistent store can implement the trait without any caller changing.

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::fmt;

/// Domain-separation tag hashed into every content digest.
pub const CONTENT_TAG: &[u8] = b"mws/version-content/1";

/// Domain-separation tag hashed into every minted token.
pub const VERSION_TAG: &[u8] = b"mws/version/1";

/// An opaque version of whatever a step touches.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Version(pub String);

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A SHA-256 (or any bytes) as lower-case hexadecimal characters.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from(b"0123456789abcdef"[usize::from(b >> 4)]));
        s.push(char::from(b"0123456789abcdef"[usize::from(b & 15)]));
    }
    s
}

fn put(h: &mut Sha256, bytes: &[u8]) {
    // A length prefix, so two different splits never hash alike.
    h.update(u32::try_from(bytes.len()).unwrap_or(u32::MAX).to_be_bytes());
    h.update(bytes);
}

/// The digest of a subject's content (its stable typed form, as JSON).
#[must_use]
pub fn content_digest(canonical: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(CONTENT_TAG);
    h.update(canonical);
    h.finalize().into()
}

/// What counts generations of each subject's content.
///
/// Only the host's own observation moves a generation ([`observe`]); a read
/// only looks up ([`current`]) and records nothing, so what one principal
/// reads can never change a token another principal sees.
///
/// [`observe`]: VersionLedger::observe
/// [`current`]: VersionLedger::current
pub trait VersionLedger: Send {
    /// The host saw `digest` as the content of `subject`. The generation
    /// moves (1 the first time) when the digest is not the one last
    /// observed, and never goes back to one it has used.
    fn observe(&mut self, subject: &str, digest: &[u8; 32]);

    /// The generation a read of `subject` with `digest` uses, recording
    /// nothing: the last observed generation when `digest` is the one last
    /// observed, one more when it is not (the next observation of it will
    /// count the same generation), and 0 for a subject never observed.
    fn current(&self, subject: &str, digest: &[u8; 32]) -> u64;

    /// A value that differs between runs of the host, hashed into every
    /// token so tokens never repeat across a restart that resets the count.
    fn epoch(&self) -> i64;
}

/// Generations in memory. They start again when the host does.
#[derive(Debug)]
pub struct MemoryLedger {
    epoch: i64,
    seen: BTreeMap<String, ([u8; 32], u64)>,
}

impl MemoryLedger {
    /// A ledger with this epoch (any value that differs between runs).
    #[must_use]
    pub fn with_epoch(epoch: i64) -> Self {
        MemoryLedger {
            epoch,
            seen: BTreeMap::new(),
        }
    }

    /// The generation last observed for `subject`, if any (for tests).
    #[must_use]
    pub fn observed(&self, subject: &str) -> Option<u64> {
        self.seen.get(subject).map(|(_, g)| *g)
    }

    /// How many subjects have been observed (for tests).
    #[must_use]
    pub fn subjects(&self) -> usize {
        self.seen.len()
    }
}

impl VersionLedger for MemoryLedger {
    fn observe(&mut self, subject: &str, digest: &[u8; 32]) {
        match self.seen.get_mut(subject) {
            Some((last, generation)) => {
                if last != digest {
                    *last = *digest;
                    *generation = generation.saturating_add(1);
                }
            }
            None => {
                self.seen.insert(subject.to_owned(), (*digest, 1));
            }
        }
    }

    fn current(&self, subject: &str, digest: &[u8; 32]) -> u64 {
        match self.seen.get(subject) {
            Some((last, generation)) if last == digest => *generation,
            Some((_, generation)) => generation.saturating_add(1),
            None => 0,
        }
    }

    fn epoch(&self) -> i64 {
        self.epoch
    }
}

/// A version token for `subject` at `generation` with `digest`. `complete`
/// is true for a complete read (`v:`), false for a projected or cut one
/// (`pv:`).
#[must_use]
pub fn token(
    epoch: i64,
    subject: &str,
    generation: u64,
    digest: &[u8; 32],
    complete: bool,
) -> String {
    let mut h = Sha256::new();
    h.update(VERSION_TAG);
    h.update(epoch.to_be_bytes());
    put(&mut h, subject.as_bytes());
    h.update(generation.to_be_bytes());
    h.update(digest);
    h.update([u8::from(complete)]);
    let out: [u8; 32] = h.finalize().into();
    format!("{}{}", if complete { "v:" } else { "pv:" }, hex(&out[..8]))
}

/// Mint the opaque [`Version`] a read of `subject` with `digest` carries,
/// from the ledger's current generation and epoch. Records nothing.
#[must_use]
pub fn mint(
    ledger: &dyn VersionLedger,
    subject: &str,
    digest: &[u8; 32],
    complete: bool,
) -> Version {
    let generation = ledger.current(subject, digest);
    Version(token(ledger.epoch(), subject, generation, digest, complete))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_never_comes_back_after_a_b_a() {
        let mut ledger = MemoryLedger::with_epoch(5);
        let a = content_digest(b"A");
        let b = content_digest(b"B");
        let mut seen = Vec::new();
        for d in [&a, &b, &a, &a, &b] {
            ledger.observe("item/x", d);
            let g = ledger.current("item/x", d);
            seen.push((g, token(ledger.epoch(), "item/x", g, d, true)));
        }
        assert_eq!(seen[2].0, 3);
        // Unchanged content keeps its token.
        assert_eq!(seen[2].1, seen[3].1);
        // A, B, A: three different tokens.
        assert_ne!(seen[0].1, seen[1].1);
        assert_ne!(seen[0].1, seen[2].1);
        assert_ne!(seen[1].1, seen[2].1);
        assert_ne!(seen[3].1, seen[4].1);
    }

    #[test]
    fn a_token_never_comes_back_after_a_b_a_without_a_read() {
        let mut ledger = MemoryLedger::with_epoch(5);
        let a = content_digest(b"A");
        let b = content_digest(b"B");
        ledger.observe("usb", &a);
        let first = mint(&ledger, "usb", &a, true);
        // Reads record nothing: any number leave the ledger as it was.
        for _ in 0..10 {
            assert_eq!(ledger.current("usb", &a), 1);
            assert_eq!(ledger.current("usb", &b), 2);
        }
        assert_eq!(ledger.observed("usb"), Some(1));
        // B and A are observed with no read between.
        ledger.observe("usb", &b);
        ledger.observe("usb", &a);
        let again = mint(&ledger, "usb", &a, true);
        assert_ne!(first, again);
        // A subject never observed has generation 0, and a read of it
        // records nothing.
        assert_eq!(ledger.current("never", &a), 0);
        assert_eq!(ledger.subjects(), 1);
        // A read of changed content uses the generation the next tick will.
        let ahead = ledger.current("usb", &b);
        ledger.observe("usb", &b);
        assert_eq!(ahead, ledger.current("usb", &b));
    }

    #[test]
    fn a_token_differs_across_subjects_epochs_and_completeness() {
        let d = content_digest(b"A");
        let t = token(1, "a", 1, &d, true);
        assert_ne!(t, token(1, "b", 1, &d, true));
        assert_ne!(t, token(2, "a", 1, &d, true));
        assert!(t.starts_with("v:") && t.len() == 2 + 16);
        let p = token(1, "a", 1, &d, false);
        assert!(p.starts_with("pv:") && p.len() == 3 + 16);
        assert_ne!(&t[2..], &p[3..]);
    }

    #[test]
    fn mint_matches_token_and_is_opaque() {
        let mut ledger = MemoryLedger::with_epoch(9);
        let d = content_digest(b"A");
        ledger.observe("s", &d);
        let v = mint(&ledger, "s", &d, false);
        assert_eq!(v.0, token(9, "s", 1, &d, false));
        assert!(v.to_string().starts_with("pv:"));
    }
}
