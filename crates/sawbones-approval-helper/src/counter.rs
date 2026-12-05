//! The per-signer counter (HWS-APR-5): one strictly rising number for each
//! kind's key, stored **before** the signature is made, so a crash burns a
//! number and never reuses one.

use crate::kind::Kind;
use std::collections::HashMap;
use std::path::PathBuf;

/// A counter value. Starts at 1; 0 is never signed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Counter(u64);

impl Counter {
    /// A counter value taken from an approval on the brain's side.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// The number.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Why a counter could not be reserved.
#[derive(Debug, thiserror::Error)]
pub enum CounterError {
    /// The stored value is not a number. It is never reset, since a reset
    /// would reopen old approvals.
    #[error("counter store is corrupt")]
    Corrupt,
    /// The counter is at its largest value.
    #[error("counter is exhausted")]
    Exhausted,
    /// Reading or writing the store failed.
    #[error("counter store io: {0}")]
    Io(String),
}

/// Where the counters live.
pub trait CounterStore {
    /// Takes the next number for `kind` and makes it durable before it
    /// returns. A failure gives no number.
    ///
    /// # Errors
    /// [`CounterError`] if the store is unreadable, corrupt or exhausted.
    fn reserve(&mut self, kind: Kind) -> Result<Counter, CounterError>;
}

/// Counters in memory, for tests and simulation. Lost on exit, so never for
/// a real bench.
#[derive(Debug, Default)]
pub struct MemoryCounters(HashMap<Kind, u64>);

impl CounterStore for MemoryCounters {
    fn reserve(&mut self, kind: Kind) -> Result<Counter, CounterError> {
        let slot = self.0.entry(kind).or_insert(0);
        *slot = slot.checked_add(1).ok_or(CounterError::Exhausted)?;
        Ok(Counter(*slot))
    }
}

/// One file per kind in a directory: the last number reserved, in decimal.
/// Written to a temporary file, synced, renamed over the old one, and the
/// directory synced.
#[derive(Debug)]
pub struct FileCounters {
    dir: PathBuf,
}

impl FileCounters {
    /// Counters under `dir`, which must exist.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn io(e: &std::io::Error) -> CounterError {
        CounterError::Io(e.to_string())
    }
}

impl FileCounters {
    /// Locks the kind's file, reads the last value, and lets `next` choose
    /// the value to store from it. Stores it atomically and durably.
    fn update(
        &self,
        kind: Kind,
        next: impl FnOnce(u64) -> Result<Option<u64>, CounterError>,
    ) -> Result<Option<u64>, CounterError> {
        use std::io::Write;
        // One update at a time per kind, across processes: two callers
        // must never read the same last value.
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join(format!("{}.lock", kind.wire_name())))
            .map_err(|e| Self::io(&e))?;
        lock.lock().map_err(|e| Self::io(&e))?;
        let path = self.dir.join(format!("{}.counter", kind.wire_name()));
        let last = match std::fs::read_to_string(&path) {
            Ok(text) => {
                let digits = text.strip_suffix('\n').unwrap_or(&text);
                if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(CounterError::Corrupt);
                }
                digits.parse::<u64>().map_err(|_| CounterError::Corrupt)?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => return Err(Self::io(&e)),
        };
        // `None`: nothing to store, and the file is left alone.
        let Some(value) = next(last)? else {
            return Ok(None);
        };
        let tmp = self.dir.join(format!("{}.counter.tmp", kind.wire_name()));
        let _ = std::fs::remove_file(&tmp);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| Self::io(&e))?;
        file.write_all(format!("{value}\n").as_bytes())
            .map_err(|e| Self::io(&e))?;
        file.sync_all().map_err(|e| Self::io(&e))?;
        drop(file);
        std::fs::rename(&tmp, &path).map_err(|e| Self::io(&e))?;
        std::fs::File::open(&self.dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| Self::io(&e))?;
        Ok(Some(value))
    }

    fn set_if_above(&self, kind: Kind, counter: u64) -> Result<(), LedgerError> {
        let stored = self.update(kind, |last| Ok((counter > last).then_some(counter)))?;
        if stored.is_some() {
            Ok(())
        } else {
            Err(LedgerError::NotAbove)
        }
    }
}

impl CounterStore for FileCounters {
    fn reserve(&mut self, kind: Kind) -> Result<Counter, CounterError> {
        self.update(kind, |last| {
            last.checked_add(1).map(Some).ok_or(CounterError::Exhausted)
        })?
        .map(Counter)
        .ok_or(CounterError::Corrupt)
    }
}

/// The brain's side: the highest counter accepted from each kind's key.
/// A counter is accepted once, and only if it is above the last one
/// (HWS-APR-5). The value is durable before [`Ledger::accept`] returns, so
/// a restart cannot reopen an approval that was already acted on.
pub trait Ledger {
    /// Records `counter` for `kind` if it is above the last accepted one.
    ///
    /// # Errors
    /// [`LedgerError::NotAbove`] for a replay or an old value (nothing
    /// changes), or a store failure.
    fn accept(&mut self, kind: Kind, counter: u64) -> Result<(), LedgerError>;
}

/// Why a counter was not accepted.
#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    /// Zero, or not above the last accepted counter.
    #[error("counter is not above the last accepted one")]
    NotAbove,
    /// The stored value is corrupt; never reset.
    #[error("ledger is corrupt")]
    Corrupt,
    /// Reading or writing the store failed.
    #[error("ledger io: {0}")]
    Io(String),
}

impl From<CounterError> for LedgerError {
    fn from(e: CounterError) -> Self {
        match e {
            CounterError::Corrupt => LedgerError::Corrupt,
            CounterError::Exhausted => LedgerError::NotAbove,
            CounterError::Io(m) => LedgerError::Io(m),
        }
    }
}

/// A ledger in memory, for tests. Lost on exit.
#[derive(Debug, Default)]
pub struct MemoryLedger(HashMap<Kind, u64>);

impl Ledger for MemoryLedger {
    fn accept(&mut self, kind: Kind, counter: u64) -> Result<(), LedgerError> {
        let last = self.0.entry(kind).or_insert(0);
        if counter <= *last {
            return Err(LedgerError::NotAbove);
        }
        *last = counter;
        Ok(())
    }
}

impl Ledger for FileCounters {
    fn accept(&mut self, kind: Kind, counter: u64) -> Result<(), LedgerError> {
        self.set_if_above(kind, counter)
    }
}
