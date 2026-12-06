//! The file journal (Unix only): the default [`Journal`] in
//! [`Mode::Ordered`] (#538).
//!
//! Ported from S.A.W.'s intent journal. An append-only, hash-chained file
//! with one writer. A change goes through it in two steps: the **intent**
//! (principal with session, idempotency key, request digest, plan id, steps)
//! is written and synced **before the first effect**, and the **outcome**
//! (the receipt and each step's before-value) is appended after. This module
//! is compiled on Unix only: the one-writer lock and the permission checks
//! use Unix file metadata.
//!
//! ## What it promises, and no more
//!
//! - If the journal cannot be written, no write happens: the engine runs no
//!   effect unless [`Journal::append_intent`] succeeded, which happens only
//!   after the intent line and the head mirror are both synced. After any
//!   failed write the journal refuses every further write until it is opened
//!   again, so the file never holds a line the host did not see land.
//!   A failure before anything is written reaches a caller of the
//!   [`Journal`] trait as [`JournalError::Unavailable`] (reported as
//!   [`JOURNAL_UNAVAILABLE`], #475); a failure after the bytes were handed to
//!   the OS (durability unknown) as [`JournalError::Unknown`]; a key or
//!   outcome the host got wrong as [`JournalError::Invalid`].
//! - After a crash, an intent with no outcome is listed by
//!   [`Journal::unsettled`]. It is never reported as failed and never
//!   retried here; the host settles it after the restart by appending an
//!   outcome for that sequence.
//! - **The head is mirrored** to a second file outside the journal's
//!   directory. At open, the journal is refused for writing if its head has
//!   gone backwards against the mirror, or has forked from it. A mirror that
//!   lags by exactly one entry is accepted (a crash between the journal's
//!   sync and the mirror's leaves exactly that), and a journal with entries
//!   and no mirror is refused (#474). Deleting both files together is not
//!   caught here.
//! - **One writer.** [`FileJournal::open`] takes an exclusive, non-blocking
//!   lock on the journal file, held until the journal is dropped; a second
//!   open fails with [`FileJournalError::Locked`] and touches nothing.
//!
//! ## Format
//!
//! One line per entry: 64 lowercase hex digits, a space, a JSON object, a
//! newline. The hex is SHA-256 over a domain tag (`mws/journal/1`), the
//! previous entry's hash (32 zero bytes for the first) and the JSON bytes
//! exactly as written. The JSON holds `seq` (1, 2, 3, ...: never reused),
//! `at_ms` (host clock, milliseconds) and `body`, an intent or an outcome.
//! A last line with no newline, or a tail of zero bytes, is a torn write: it
//! is cut off at open and counted. Any other damage (a line that does not
//! parse, a hash that does not chain, a sequence out of order, a key bound
//! twice, an outcome with no open intent) refuses the journal for writing.
//!
//! ## The fence
//!
//! The state directory must be a real directory of the host's user with no
//! group or other bit, `journal/` is made 0700, the file and the mirror
//! 0600, links are refused, and the whole tree must pass the state tree
//! check. There is no ACL check (it would need a dependency).
//!
//! ## Idempotency keys
//!
//! The journal keeps an [`IdempotencyIndex`], built when it is opened and
//! kept current by every append ([`FileJournal::idempotency`]). The engine
//! looks a key up first; this journal also refuses to bind a key that is not
//! free, so a second effect for one key cannot be journaled by a caller that
//! skipped the check.

pub use crate::fsutil::PathProblem;
use crate::fsutil::{check_state_tree, open_regular, sync_dir};
use crate::idempotency::{IdempotencyIndex, KeyStatus};
use crate::journal::{Intent, Journal, JournalError, Mode, Outcome, Record, Seq};
use crate::version::hex;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The journal's directory under the state directory.
pub const JOURNAL_DIR: &str = "journal";
/// The journal file in [`JOURNAL_DIR`].
pub const JOURNAL_FILE: &str = "intents.jrn";
/// The head mirror, in the state directory itself (a second place, outside
/// the journal's directory).
pub const MIRROR_FILE: &str = "journal-head";
/// The typed refusal code for every call that needs the journal while it
/// cannot be written (#475).
pub const JOURNAL_UNAVAILABLE: &str = "journal_unavailable";
/// The longest line the journal writes or accepts, in bytes. A plan of 50 or
/// more steps with before-values fits.
pub const MAX_LINE: usize = 4 * 1024 * 1024;

/// Most steps in one intent the journal accepts (the host's own limit,
/// `EngineConfig::max_steps`, is usually far lower).
pub const MAX_INTENT_STEPS: usize = 4096;

/// Longest idempotency key, request digest, plan id, agent or session the
/// journal accepts, in bytes.
pub const MAX_FIELD: usize = 256;

/// The domain tag hashed in front of every entry.
const CHAIN_TAG: &[u8] = b"mws/journal/1\0";
/// The first line of the mirror file.
const MIRROR_MAGIC: &str = "mws/journal-head/1";

/// The body of one journal entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
enum Body {
    Intent(Intent),
    Outcome(Outcome),
}

/// One entry as it is on disk.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Entry {
    seq: Seq,
    at_ms: u64,
    body: Body,
}

impl Entry {
    fn record(&self) -> Record {
        match &self.body {
            Body::Intent(i) => Record::Intent(self.seq, i.clone()),
            Body::Outcome(o) => Record::Outcome(self.seq, o.clone()),
        }
    }
}

/// Why the file journal could not be opened or written. Host-written; no
/// file content. Through the [`Journal`] trait every one of these is
/// [`JournalError::Unavailable`], except a write of unknown durability
/// ([`JournalError::Unknown`]) and a host's bad key or intent
/// ([`JournalError::Invalid`], nothing written).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileJournalError {
    /// The state directory is not a private directory of the host's user.
    StateDir,
    /// The journal directory, file or mirror is not the host's private
    /// regular file.
    Fence,
    /// The state tree check refused.
    Tree(PathProblem),
    /// A line in the journal is damaged: it does not parse, does not chain,
    /// is out of order, or does not fit what came before. The number is the
    /// 1-based line.
    Damaged(u64),
    /// The mirror says the journal had more entries than it has now.
    HeadWentBackwards,
    /// The mirror names an entry whose hash differs from the journal's.
    Forked,
    /// The mirror is missing while the journal holds any entry (#474), or
    /// lags by more than the one entry a crash can leave.
    MirrorStale,
    /// The mirror file does not parse.
    MirrorDamaged,
    /// An earlier write failed; nothing more is written until the journal is
    /// opened again.
    Poisoned,
    /// A file operation failed.
    Io(&'static str),
    /// An entry would be longer than [`MAX_LINE`]; nothing was written.
    TooLong,
    /// Another journal handle holds the lock on the journal file.
    Locked,
    /// The outcome names no intent, or an intent that has no open slot.
    NoOpenIntent,
    /// The key is bound to an unsettled intent of the same agent.
    KeyInFlight,
    /// The key is bound to a settled intent of the same request: replay it.
    KeyBound,
    /// The key is bound to a different request of the same agent.
    KeyReused,
    /// The intent is malformed (no steps, too many, or a field empty or too
    /// long); nothing was written.
    BadIntent(&'static str),
}

impl fmt::Display for FileJournalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StateDir => {
                f.write_str("the state directory is not a private directory of the host's user")
            }
            Self::Fence => {
                f.write_str("the journal or its head mirror is not the host's private regular file")
            }
            Self::Tree(p) => write!(f, "the journal directory failed the state tree check: {p:?}"),
            Self::Damaged(n) => write!(
                f,
                "the journal is damaged at line {n}; it is refused for writing"
            ),
            Self::HeadWentBackwards => f.write_str(
                "the journal's head has gone backwards against its mirror; it is refused for writing",
            ),
            Self::Forked => f.write_str(
                "the journal has forked from its head mirror; it is refused for writing",
            ),
            Self::MirrorStale => f.write_str(
                "the journal's head mirror is missing or stale; it is refused for writing",
            ),
            Self::MirrorDamaged => f.write_str(
                "the journal's head mirror is damaged; the journal is refused for writing",
            ),
            Self::Poisoned => f.write_str(
                "an earlier journal write failed; no write happens until the journal is reopened",
            ),
            Self::Io(what) => write!(f, "a journal file operation failed: {what}"),
            Self::TooLong => {
                f.write_str("a journal entry would be longer than the journal accepts")
            }
            Self::Locked => f.write_str("the journal file is locked by another open journal"),
            Self::NoOpenIntent => f.write_str("there is no unsettled intent at that journal entry"),
            Self::KeyInFlight => {
                f.write_str("the key is already bound to an intent whose outcome is not settled")
            }
            Self::KeyBound => {
                f.write_str("the key is already bound to this request, whose outcome is settled")
            }
            Self::KeyReused => f.write_str("the key is already bound to a different request"),
            Self::BadIntent(why) => write!(f, "the intent is refused: {why}"),
        }
    }
}

impl std::error::Error for FileJournalError {}

impl FileJournalError {
    /// Whether this error means the journal cannot be written (#475): it is
    /// poisoned, refused at open, locked or failed on disk. Every call that
    /// would write answers the one code [`JOURNAL_UNAVAILABLE`] for these.
    /// The others are faults in the caller's request and keep their own.
    #[must_use]
    pub fn is_unavailable(&self) -> bool {
        !matches!(
            self,
            Self::TooLong
                | Self::NoOpenIntent
                | Self::KeyInFlight
                | Self::KeyBound
                | Self::KeyReused
                | Self::BadIntent(_)
        )
    }

    /// [`JOURNAL_UNAVAILABLE`] when [`FileJournalError::is_unavailable`].
    #[must_use]
    pub fn refusal_code(&self) -> Option<&'static str> {
        self.is_unavailable().then_some(JOURNAL_UNAVAILABLE)
    }
}

impl FileJournalError {
    /// Whether this is a failure after bytes were handed to the OS, so the
    /// entry may or may not be durable.
    fn is_unknown(&self) -> bool {
        matches!(
            self,
            Self::Io(
                "append to the journal"
                    | "sync the journal"
                    | "index a journal entry"
                    | "write the head mirror"
            )
        )
    }
}

impl From<FileJournalError> for JournalError {
    /// A write whose durability is unknown is [`JournalError::Unknown`]; a
    /// key or intent the host got wrong (nothing written) is
    /// [`JournalError::Invalid`]; everything else is
    /// [`JournalError::Unavailable`].
    fn from(e: FileJournalError) -> Self {
        let msg = e.to_string();
        if e.is_unknown() {
            JournalError::Unknown(msg)
        } else if matches!(
            e,
            FileJournalError::TooLong
                | FileJournalError::NoOpenIntent
                | FileJournalError::KeyInFlight
                | FileJournalError::KeyBound
                | FileJournalError::KeyReused
                | FileJournalError::BadIntent(_)
        ) {
            JournalError::Invalid(msg)
        } else {
            JournalError::Unavailable(msg)
        }
    }
}

/// What opening the journal found.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpenStats {
    /// Entries read.
    pub entries: u64,
    /// Bytes cut off a torn tail.
    pub torn_bytes: u64,
    /// Whether the mirror lagged by one entry (a crash between the journal's
    /// sync and the mirror's).
    pub mirror_lagged: bool,
}

/// Tests only: where the next append fails.
/// Bounds an intent before it is written, so a caller cannot grow the
/// journal (read whole at open) or the in-memory index without limit.
fn check_intent(i: &Intent) -> Result<(), FileJournalError> {
    let field = |s: &str| !s.is_empty() && s.len() <= MAX_FIELD;
    if i.steps.is_empty() || i.steps.len() > MAX_INTENT_STEPS {
        return Err(FileJournalError::BadIntent(
            "it needs between 1 and 4096 steps",
        ));
    }
    if !field(&i.idempotency_key) || !field(&i.request_digest) {
        return Err(FileJournalError::BadIntent(
            "the idempotency key and request digest must be 1 to 256 bytes",
        ));
    }
    if !field(&i.principal.agent) || !field(&i.principal.session) {
        return Err(FileJournalError::BadIntent(
            "the agent and session must be 1 to 256 bytes",
        ));
    }
    if i.plan_id.as_deref().is_some_and(|p| !field(p)) {
        return Err(FileJournalError::BadIntent(
            "a plan id must be 1 to 256 bytes",
        ));
    }
    Ok(())
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailAt {
    /// Half the line is written, then the write fails.
    HalfLine,
    /// The line is written; its sync fails.
    Sync,
    /// The line is synced; the mirror write fails.
    Mirror,
}

/// The file journal. Owned by the host's one writer thread.
pub struct FileJournal {
    path: PathBuf,
    mirror: PathBuf,
    state_dir: PathBuf,
    file: File,
    entries: Vec<Entry>,
    /// The chain hash of each entry, in step with `entries`.
    hashes: Vec<[u8; 32]>,
    head: [u8; 32],
    open: BTreeSet<Seq>,
    index: IdempotencyIndex,
    poisoned: bool,
    stats: OpenStats,
    clock: fn() -> u64,
    #[cfg(test)]
    fail_next: Option<FailAt>,
}

impl fmt::Debug for FileJournal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileJournal")
            .field("entries", &self.entries.len())
            .field("poisoned", &self.poisoned)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

fn system_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn chain(prev: &[u8; 32], json: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(CHAIN_TAG);
    h.update(prev);
    h.update(json);
    h.finalize().into()
}

fn io_sync_dir(dir: &Path) -> Result<(), FileJournalError> {
    sync_dir(dir).map_err(|_| FileJournalError::Io("sync a directory"))
}

fn parse_hex32(s: &str) -> Option<[u8; 32]> {
    let b = s.as_bytes();
    if b.len() != 64 {
        return None;
    }
    let nib = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = (nib(b[2 * i])? << 4) | nib(b[2 * i + 1])?;
    }
    Some(out)
}

/// What [`parse`] found: the entries, each entry's hash and the length of
/// the good part.
type Parsed = (Vec<Entry>, Vec<[u8; 32]>, usize);

/// Parses the journal's bytes. A torn tail is left for the caller to cut.
fn parse(bytes: &[u8]) -> Result<Parsed, FileJournalError> {
    let mut entries = Vec::new();
    let mut hashes = Vec::new();
    let mut head = [0u8; 32];
    let mut pos = 0;
    let mut line_no = 0u64;
    while pos < bytes.len() {
        let rest = &bytes[pos..];
        let Some(nl) = rest.iter().position(|b| *b == b'\n') else {
            // No newline: a torn last write, or a zero-filled tail.
            break;
        };
        line_no += 1;
        let line = &rest[..nl];
        let bad = FileJournalError::Damaged(line_no);
        if line.len() < 66 || line.len() > MAX_LINE || line[64] != b' ' {
            // A zero-filled tail with a stray newline in it is still damage:
            // only a tail with no newline is a torn write.
            return Err(bad);
        }
        let hash_text = std::str::from_utf8(&line[..64]).map_err(|_| bad.clone())?;
        let hash = parse_hex32(hash_text).ok_or_else(|| bad.clone())?;
        let json = &line[65..];
        if chain(&head, json) != hash {
            return Err(bad);
        }
        let entry: Entry = serde_json::from_slice(json).map_err(|_| bad.clone())?;
        // Written by this module, the JSON is canonical; anything else is
        // damage even if it parses.
        let again = serde_json::to_vec(&entry).map_err(|_| bad.clone())?;
        if again != json || entry.seq != line_no {
            return Err(bad);
        }
        entries.push(entry);
        hashes.push(hash);
        head = hash;
        pos += nl + 1;
    }
    Ok((entries, hashes, pos))
}

fn mirror_text(seq: u64, head: &[u8; 32]) -> String {
    format!("{MIRROR_MAGIC}\n{seq} {}\n", hex(head))
}

fn parse_mirror(text: &str) -> Option<(u64, [u8; 32])> {
    let mut lines = text.split('\n');
    if lines.next()? != MIRROR_MAGIC {
        return None;
    }
    let (seq, hash) = lines.next()?.split_once(' ')?;
    if !lines.next()?.is_empty() || lines.next().is_some() {
        return None;
    }
    if seq.is_empty() || seq.len() > 20 || !seq.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((seq.parse().ok()?, parse_hex32(hash)?))
}

fn open_file(path: &Path, me: u32, write: bool) -> Result<Option<File>, FileJournalError> {
    open_regular(path, me, write).map_err(|_| FileJournalError::Fence)
}

impl FileJournal {
    /// Opens (or creates) the journal under `state_dir`, with the head mirror
    /// at `state_dir/journal-head`. `me` is the host user's uid.
    ///
    /// Every ancestor of `state_dir` must be owned by root or by `me` and
    /// not writable by anyone else: the journal checks `state_dir` and what
    /// is under it, and opens files by path, so a writable ancestor would let
    /// another user swap the directory between the check and an open.
    ///
    /// Takes an exclusive, non-blocking lock on the journal file first, so a
    /// second open of the same state directory fails with
    /// [`FileJournalError::Locked`]. Then checks the fence, reads and
    /// verifies every entry, cuts a torn tail, checks the head against the
    /// mirror, rebuilds the key index, then brings the mirror up to the head.
    ///
    /// # Errors
    ///
    /// [`FileJournalError::Locked`] if another journal holds the file;
    /// otherwise a [`FileJournalError`]. A damaged journal, a head that went
    /// backwards or forked, or a missing or stale mirror refuse the journal:
    /// the host then makes no change at all.
    pub fn open(state_dir: &Path, me: u32) -> Result<Self, FileJournalError> {
        let m = fs::symlink_metadata(state_dir).map_err(|_| FileJournalError::StateDir)?;
        if !m.is_dir() || m.uid() != me || m.mode() & 0o077 != 0 {
            return Err(FileJournalError::StateDir);
        }
        let dir = state_dir.join(JOURNAL_DIR);
        match fs::symlink_metadata(&dir) {
            Ok(m) => {
                if !m.is_dir() || m.uid() != me || m.mode() & 0o077 != 0 {
                    return Err(FileJournalError::Fence);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&dir)
                    .map_err(|_| FileJournalError::Io("create the journal directory"))?;
                io_sync_dir(state_dir)?;
            }
            Err(_) => return Err(FileJournalError::Fence),
        }
        check_state_tree(&dir, me).map_err(FileJournalError::Tree)?;

        let path = dir.join(JOURNAL_FILE);
        let mirror = state_dir.join(MIRROR_FILE);
        let mut file = match open_file(&path, me, true)? {
            Some(f) => f,
            None => {
                // create_new does not follow a link at the path.
                let f = OpenOptions::new()
                    .read(true)
                    .append(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&path)
                    .map_err(|_| FileJournalError::Io("create the journal file"))?;
                f.sync_all()
                    .map_err(|_| FileJournalError::Io("sync the journal file"))?;
                io_sync_dir(&dir)?;
                check_state_tree(&dir, me).map_err(FileJournalError::Tree)?;
                f
            }
        };
        // One writer: held until the journal is dropped. Taken before the
        // file is read or cut, so a refused open touches nothing.
        file.try_lock().map_err(|e| match e {
            std::fs::TryLockError::WouldBlock => FileJournalError::Locked,
            std::fs::TryLockError::Error(_) => FileJournalError::Io("lock the journal file"),
        })?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|_| FileJournalError::Io("read the journal file"))?;
        let (entries, hashes, good) = parse(&bytes)?;
        let head = hashes.last().copied().unwrap_or([0u8; 32]);
        let mut stats = OpenStats {
            entries: entries.len() as u64,
            ..OpenStats::default()
        };
        if good < bytes.len() {
            // A tail with no newline is a torn last write (a zero-filled
            // tail has none either). Anything else is damage; `parse`
            // already stopped at the first line with a newline that failed.
            if bytes[good..].contains(&b'\n') {
                return Err(FileJournalError::Damaged(stats.entries + 1));
            }
            stats.torn_bytes = (bytes.len() - good) as u64;
            file.set_len(good as u64)
                .map_err(|_| FileJournalError::Io("cut the journal's torn tail"))?;
            file.sync_all()
                .map_err(|_| FileJournalError::Io("sync the journal file"))?;
        }

        // The head against its mirror.
        let last = stats.entries;
        let mirrored = match open_file(&mirror, me, false)? {
            Some(f) => {
                let mut text = String::new();
                f.take(256)
                    .read_to_string(&mut text)
                    .map_err(|_| FileJournalError::MirrorDamaged)?;
                Some(parse_mirror(&text).ok_or(FileJournalError::MirrorDamaged)?)
            }
            None => None,
        };
        match mirrored {
            // Opening writes the mirror before the first entry can be
            // appended, so entries with no mirror mean it was removed (#474).
            None if last > 0 => return Err(FileJournalError::MirrorStale),
            None => {}
            Some((seq, _)) if seq > last => return Err(FileJournalError::HeadWentBackwards),
            Some((seq, _)) if seq + 1 < last => return Err(FileJournalError::MirrorStale),
            Some((seq, hash)) => {
                let at = match seq.checked_sub(1) {
                    None => [0u8; 32],
                    Some(i) => usize::try_from(i)
                        .ok()
                        .and_then(|i| hashes.get(i).copied())
                        .ok_or(FileJournalError::Forked)?,
                };
                if at != hash {
                    return Err(FileJournalError::Forked);
                }
                stats.mirror_lagged = seq < last;
            }
        }

        let mut open = BTreeSet::new();
        let mut index = IdempotencyIndex::new();
        for e in &entries {
            let fits = match &e.body {
                Body::Intent(_) => index.apply(&e.record()) && open.insert(e.seq),
                Body::Outcome(o) => {
                    o.intent.is_some_and(|s| open.remove(&s)) && index.apply(&e.record())
                }
            };
            if !fits {
                return Err(FileJournalError::Damaged(e.seq));
            }
        }

        let mut j = FileJournal {
            path,
            mirror,
            state_dir: state_dir.to_owned(),
            file,
            entries,
            hashes,
            head,
            open,
            index,
            poisoned: false,
            stats,
            clock: system_ms,
            #[cfg(test)]
            fail_next: None,
        };
        if j.stats.mirror_lagged || mirrored.is_none() {
            j.write_mirror()?;
        }
        Ok(j)
    }

    /// Closes and reopens the journal in place, as a restart would: the
    /// lock is released first, then the file is read and checked again. On
    /// an error the journal is poisoned and writes nothing.
    ///
    /// # Errors
    ///
    /// Whatever [`FileJournal::open`] returns.
    pub fn reopen(&mut self, me: u32) -> Result<(), FileJournalError> {
        let dir = self.state_dir.clone();
        let clock = self.clock;
        let _ = self.file.unlock();
        match FileJournal::open(&dir, me) {
            Ok(mut fresh) => {
                fresh.clock = clock;
                *self = fresh;
                Ok(())
            }
            Err(e) => {
                self.poisoned = true;
                Err(e)
            }
        }
    }

    /// Replaces the clock that stamps outcomes (intents carry their own
    /// time), for a host or a test with its own notion of now.
    pub fn set_clock(&mut self, clock: fn() -> u64) {
        self.clock = clock;
    }

    /// What opening found.
    #[must_use]
    pub fn stats(&self) -> OpenStats {
        self.stats
    }

    /// The idempotency index, built at open and kept current by every
    /// append.
    #[must_use]
    pub fn idempotency(&self) -> &IdempotencyIndex {
        &self.index
    }

    /// The number of entries.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.entries.len() as u64
    }

    /// Whether the journal has no entry.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The chain hash of the entry `seq`: what the chain check computes over
    /// the domain tag, the previous hash and the entry's JSON, and what the
    /// line starts with on disk (a receipt's `journal.sha256`). `None` for a
    /// sequence that is not in the journal.
    #[must_use]
    pub fn entry_hash(&self, seq: Seq) -> Option<[u8; 32]> {
        let i = usize::try_from(seq.checked_sub(1)?).ok()?;
        self.hashes.get(i).copied()
    }

    /// The head: the last sequence number (0 when empty) and its hash.
    #[must_use]
    pub fn head(&self) -> (Seq, [u8; 32]) {
        (self.entries.len() as u64, self.head)
    }

    /// Whether an earlier write failed. A poisoned journal refuses every
    /// write until it is opened again.
    #[must_use]
    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// The path of the journal file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn write_mirror(&mut self) -> Result<(), FileJournalError> {
        #[cfg(test)]
        if self.fail_next == Some(FailAt::Mirror) {
            self.fail_next = None;
            return Err(FileJournalError::Io("write the head mirror"));
        }
        let (seq, head) = self.head();
        let tmp = self.state_dir.join(format!("{MIRROR_FILE}.tmp"));
        let _ = fs::remove_file(&tmp);
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|_| FileJournalError::Io("write the head mirror"))?;
        f.write_all(mirror_text(seq, &head).as_bytes())
            .and_then(|()| f.sync_all())
            .map_err(|_| FileJournalError::Io("write the head mirror"))?;
        fs::rename(&tmp, &self.mirror)
            .map_err(|_| FileJournalError::Io("write the head mirror"))?;
        io_sync_dir(&self.state_dir)
    }

    /// Appends one entry: the line, its sync, then the mirror. Any failure
    /// after the first byte is written poisons the journal.
    fn append(&mut self, body: Body, at_ms: u64) -> Result<Seq, FileJournalError> {
        if self.poisoned {
            return Err(FileJournalError::Poisoned);
        }
        let seq = self.entries.len() as u64 + 1;
        let entry = Entry { seq, at_ms, body };
        let json =
            serde_json::to_vec(&entry).map_err(|_| FileJournalError::Io("encode an entry"))?;
        if json.len() + 66 > MAX_LINE {
            return Err(FileJournalError::TooLong);
        }
        let hash = chain(&self.head, &json);
        let mut line = Vec::with_capacity(json.len() + 66);
        line.extend_from_slice(hex(&hash).as_bytes());
        line.push(b' ');
        line.extend_from_slice(&json);
        line.push(b'\n');

        self.poisoned = true;
        #[cfg(test)]
        match self.fail_next {
            Some(FailAt::HalfLine) => {
                self.fail_next = None;
                let _ = self.file.write_all(&line[..line.len() / 2]);
                return Err(FileJournalError::Io("append to the journal"));
            }
            Some(FailAt::Sync) => {
                self.fail_next = None;
                let _ = self.file.write_all(&line);
                return Err(FileJournalError::Io("sync the journal"));
            }
            _ => {}
        }
        self.file
            .write_all(&line)
            .map_err(|_| FileJournalError::Io("append to the journal"))?;
        self.file
            .sync_data()
            .map_err(|_| FileJournalError::Io("sync the journal"))?;
        if !self.index.apply(&entry.record()) {
            // An append its caller did not check: the line is on disk and
            // will read as damage at the next open. Stay poisoned.
            return Err(FileJournalError::Io("index a journal entry"));
        }
        match &entry.body {
            Body::Intent(_) => {
                self.open.insert(seq);
            }
            Body::Outcome(o) => {
                if let Some(s) = o.intent {
                    self.open.remove(&s);
                }
            }
        }
        self.entries.push(entry);
        self.hashes.push(hash);
        self.head = hash;
        self.write_mirror()?;
        self.poisoned = false;
        Ok(seq)
    }

    /// Writes and syncs an intent; only after this returns may the first
    /// effect happen. [`Journal::append_intent`] is this with the error as a
    /// [`JournalError`].
    ///
    /// # Errors
    ///
    /// [`FileJournalError::KeyReused`] if the agent's key is bound to a
    /// different request, [`FileJournalError::KeyInFlight`] if it is bound to
    /// this request and not settled, [`FileJournalError::KeyBound`] if it is
    /// bound to this request and settled; any write failure (and then no
    /// effect may happen).
    pub fn write_intent(&mut self, intent: &Intent) -> Result<Seq, FileJournalError> {
        if self.poisoned {
            return Err(FileJournalError::Poisoned);
        }
        check_intent(intent)?;
        match self.index.lookup(
            &intent.principal,
            &intent.idempotency_key,
            &intent.request_digest,
        ) {
            KeyStatus::Free => {}
            KeyStatus::Reused { .. } => return Err(FileJournalError::KeyReused),
            KeyStatus::InFlight { .. } => return Err(FileJournalError::KeyInFlight),
            KeyStatus::Replay(_) => return Err(FileJournalError::KeyBound),
        }
        self.append(Body::Intent(intent.clone()), intent.at_ms)
    }

    /// Appends the outcome of an open intent, stamped with the journal's
    /// clock. [`Journal::append_outcome`] is this with the error as a
    /// [`JournalError`]. On a write failure the intent stays unsettled and
    /// is settled at the next open.
    ///
    /// # Errors
    ///
    /// [`FileJournalError::NoOpenIntent`] if `outcome.intent` is `None` or
    /// not an unsettled intent (nothing is written, the journal is not
    /// poisoned); any write failure.
    pub fn write_outcome(&mut self, outcome: &Outcome) -> Result<Seq, FileJournalError> {
        match outcome.intent {
            Some(s) if self.open.contains(&s) => {}
            _ => return Err(FileJournalError::NoOpenIntent),
        }
        let at = (self.clock)();
        self.append(Body::Outcome(outcome.clone()), at)
    }

    #[cfg(test)]
    pub(crate) fn fail_next(&mut self, at: FailAt) {
        self.fail_next = Some(at);
    }
}

impl Journal for FileJournal {
    fn mode(&self) -> Mode {
        Mode::Ordered
    }

    fn append_intent(&mut self, intent: &Intent) -> Result<Seq, JournalError> {
        self.write_intent(intent).map_err(Into::into)
    }

    fn append_outcome(&mut self, outcome: &Outcome) -> Result<Seq, JournalError> {
        self.write_outcome(outcome).map_err(Into::into)
    }

    fn unsettled(&self) -> Result<Vec<(Seq, Intent)>, JournalError> {
        Ok(self
            .open
            .iter()
            .filter_map(|seq| {
                let i = usize::try_from(seq - 1).ok()?;
                match self.entries.get(i) {
                    Some(Entry {
                        body: Body::Intent(intent),
                        ..
                    }) => Some((*seq, intent.clone())),
                    _ => None,
                }
            })
            .collect())
    }

    fn entry_hash_hex(&self, seq: Seq) -> Option<String> {
        self.entry_hash(seq).map(|h| hex(&h))
    }

    fn records(&self, from: Seq, limit: usize) -> Result<Vec<Record>, JournalError> {
        let start = usize::try_from(from.max(1) - 1).unwrap_or(usize::MAX);
        Ok(self
            .entries
            .iter()
            .skip(start)
            .take(limit)
            .map(Entry::record)
            .collect())
    }
}

#[cfg(test)]
mod tests;
