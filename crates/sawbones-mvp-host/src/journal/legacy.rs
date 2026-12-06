//! The fence in front of the engine's file journal (switch stage 4, #538).
//!
//! `mws_engine::file_journal::FileJournal` keeps its journal at the same
//! paths as this module's [`Journal`] (`journal/intents.jrn` and the head
//! mirror `journal-head`) and in a format that is not compatible (another
//! chain tag, `at_ms` for `at`, two entry kinds). So the two must never be
//! opened on one state directory, and a file of the old format must never
//! reach the new reader as if it were damaged.
//!
//! [`fence`] runs before the engine journal is opened, and only when the
//! daemon was started with the engine journal on. It looks at what is there:
//!
//! - **No legacy journal** (nothing there, or the engine's own file from an
//!   earlier run): [`Fence::Clear`]. The caller opens the engine journal.
//! - **A legacy journal with every intent settled** (an empty one included):
//!   the file and its mirror are renamed aside, to `intents.jrn.saw1.<epoch>`
//!   and `journal-head.saw1.<epoch>`, never deleted and never opened again,
//!   and [`Fence::MovedAside`] is returned. Keys bound before the switch are
//!   "never seen" afterwards (the plan's stated cost of a clean break).
//! - **A set-aside cut short** by a crash between its two renames (journal
//!   moved, mirror not): the mirror follows under the same epoch and
//!   [`Fence::MovedAside`] is returned.
//! - **Anything else**: [`Fence::Refused`]. Unsettled intents, a damaged
//!   journal, a missing or stale mirror, a journal of both formats, or a file
//!   the fence cannot read. Nothing is renamed, no engine journal is opened,
//!   writes stay refused, and `orient` says why. The owner settles or removes
//!   the old journal.
//!
//! The legacy file is read with [`Journal::open`], the one parser the old
//! format has, so what counts as damaged, unsettled or mirror-less here is
//! exactly what it counts as on the old path. That open takes the file's
//! lock, may cut a torn tail and may write a missing mirror of an empty
//! journal, as any start of the old path does; the handle is dropped before
//! anything is renamed.

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use super::{open_existing, Journal, JournalError, JOURNAL_DIR, JOURNAL_FILE, MIRROR_FILE};

/// The first line of the engine's head mirror.
const ENGINE_MIRROR_MAGIC: &str = "mws/journal-head/1";
/// The longest first line the fence reads: the engine's own line limit
/// plus the hash and the space.
const MAX_FIRST_LINE: u64 = 4 * 1024 * 1024 + 80;
/// The suffix of a set-aside file, before the epoch.
const ASIDE: &str = "saw1";

/// Why the fence refuses to start the engine journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// The legacy journal has intents with no outcome.
    Unsettled,
    /// The legacy journal is damaged, forked, or behind its mirror.
    Damaged,
    /// The legacy journal has entries and its head mirror is missing or stale.
    MirrorMissing,
    /// Both formats' marks are there, or the fence could not read what is.
    Unreadable,
    /// The name to set the old journal aside under is already taken.
    AsideTaken,
    /// A rename failed.
    RenameFailed,
}

impl Why {
    /// The closed word, for the log and `orient`.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Why::Unsettled => "legacy_journal_unsettled",
            Why::Damaged => "legacy_journal_damaged",
            Why::MirrorMissing => "legacy_journal_mirror_missing",
            Why::Unreadable => "legacy_journal_unreadable",
            Why::AsideTaken => "legacy_journal_aside_name_taken",
            Why::RenameFailed => "legacy_journal_rename_failed",
        }
    }

    /// What it means and what the owner does.
    #[must_use]
    pub const fn sentence(self) -> &'static str {
        match self {
            Why::Unsettled => "the old journal has intents with no outcome; settle them or remove the old journal",
            Why::Damaged => "the old journal is damaged; it is not read further, keep it for the owner and remove it to start again",
            Why::MirrorMissing => "the old journal has entries and its head mirror is missing or stale; the owner decides whether to remove both",
            Why::Unreadable => "the old journal or its mirror cannot be read as one format; the owner looks at the state directory",
            Why::AsideTaken => "a file already has the name the old journal is set aside under; the owner moves it",
            Why::RenameFailed => "the old journal could not be set aside; the owner looks at the state directory",
        }
    }
}

/// What the fence found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fence {
    /// No legacy journal. The engine journal may be opened.
    Clear,
    /// A settled legacy journal was set aside. The engine journal may be
    /// opened.
    MovedAside {
        /// Entries the old journal held.
        entries: u64,
        /// Where the journal file went.
        journal: PathBuf,
        /// Where its mirror went, if it had one.
        mirror: Option<PathBuf>,
    },
    /// The engine journal must not be opened and writes stay refused.
    Refused {
        /// Which refusal.
        why: Why,
        /// The sequence numbers of the unsettled intents, for
        /// [`Why::Unsettled`] (empty otherwise).
        unsettled: Vec<u64>,
    },
}

fn refused(why: Why) -> Fence {
    Fence::Refused {
        why,
        unsettled: Vec::new(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Legacy,
    Engine,
}

/// The format a journal's first line is in: 64 hex digits, a space, a JSON
/// object that has `at_ms` (engine) or `at` (legacy). Anything else says
/// nothing.
fn line_format(line: &[u8]) -> Option<Format> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    if line.len() < 66 || line[64] != b' ' {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&line[65..]).ok()?;
    if v.get("at_ms").is_some() {
        Some(Format::Engine)
    } else if v.get("at").is_some() {
        Some(Format::Legacy)
    } else {
        None
    }
}

/// The format a head mirror's first line is in.
fn mirror_format(first: &str) -> Option<Format> {
    match first {
        super::MIRROR_MAGIC => Some(Format::Legacy),
        ENGINE_MIRROR_MAGIC => Some(Format::Engine),
        _ => None,
    }
}

/// The marks of each format in the journal file's first line and the mirror:
/// `Err(())` when a file is there and cannot be opened safely.
fn marks(state_dir: &Path, me: u32) -> Result<(bool, bool), ()> {
    let mut legacy = false;
    let mut engine = false;
    let mut note = |f: Option<Format>| match f {
        Some(Format::Legacy) => legacy = true,
        Some(Format::Engine) => engine = true,
        None => {}
    };
    let dir = state_dir.join(JOURNAL_DIR);
    match fs::symlink_metadata(&dir) {
        // A journal file is read only through a directory that is not a
        // link; the directory's own fence is the open's to judge.
        Ok(m) if m.is_dir() => {
            if let Some(f) = open_existing(&dir.join(JOURNAL_FILE), me, false).map_err(|_| ())? {
                let mut line = Vec::new();
                BufReader::new(f.take(MAX_FIRST_LINE))
                    .read_until(b'\n', &mut line)
                    .map_err(|_| ())?;
                note(line_format(&line));
            }
        }
        Ok(_) => return Err(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(()),
    }
    if let Some(f) = open_existing(&state_dir.join(MIRROR_FILE), me, false).map_err(|_| ())? {
        let mut text = String::new();
        f.take(256).read_to_string(&mut text).map_err(|_| ())?;
        note(mirror_format(text.lines().next().unwrap_or("")));
    }
    Ok((legacy, engine))
}

fn taken(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

/// Makes a directory's renames durable. A failure is a refusal: the engine
/// journal is never opened over renames that may not survive a power loss.
fn sync(dir: &Path) -> Result<(), Why> {
    fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|_| Why::RenameFailed)
}

/// Finishes a set-aside that stopped between its two renames (a crash after
/// the journal file moved and before its mirror did). The state is: no
/// journal file, a legacy mirror, and exactly one set-aside journal whose
/// epoch has no set-aside mirror. Every completed set-aside has a mirror,
/// since opening a legacy journal writes a missing mirror of an empty one
/// and refuses a journal with entries and no mirror. `None` when that is not
/// the state; more than one candidate is refused as unreadable.
fn finish_half_move(state_dir: &Path, me: u32) -> Option<Fence> {
    let dir = state_dir.join(JOURNAL_DIR);
    match fs::symlink_metadata(dir.join(JOURNAL_FILE)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        _ => return None,
    }
    let mirror_from = state_dir.join(MIRROR_FILE);
    if !taken(&mirror_from) {
        return None;
    }
    let prefix = format!("{JOURNAL_FILE}.{ASIDE}.");
    let mut open_epochs = Vec::new();
    for entry in fs::read_dir(&dir).ok()? {
        let Ok(entry) = entry else {
            return Some(refused(Why::Unreadable));
        };
        let name = entry.file_name();
        let Some(epoch) = name.to_str().and_then(|n| n.strip_prefix(&prefix)) else {
            continue;
        };
        if epoch.parse::<i64>().is_err() {
            continue;
        }
        if !taken(&state_dir.join(format!("{MIRROR_FILE}.{ASIDE}.{epoch}"))) {
            open_epochs.push(epoch.to_owned());
        }
    }
    let epoch = match open_epochs.as_slice() {
        [] => return None,
        [one] => one.clone(),
        _ => return Some(refused(Why::Unreadable)),
    };
    let journal = dir.join(format!("{prefix}{epoch}"));
    let entries = match open_existing(&journal, me, false) {
        Ok(Some(f)) => {
            let mut n = 0u64;
            for b in BufReader::new(f).bytes() {
                match b {
                    Ok(b'\n') => n += 1,
                    Ok(_) => {}
                    Err(_) => return Some(refused(Why::Unreadable)),
                }
            }
            n
        }
        _ => return Some(refused(Why::Unreadable)),
    };
    let mirror_to = state_dir.join(format!("{MIRROR_FILE}.{ASIDE}.{epoch}"));
    if fs::rename(&mirror_from, &mirror_to).is_err() {
        return Some(refused(Why::RenameFailed));
    }
    if let Err(why) = sync(state_dir) {
        return Some(refused(why));
    }
    Some(Fence::MovedAside {
        entries,
        journal,
        mirror: Some(mirror_to),
    })
}

/// Renames the legacy journal file and mirror aside, under `epoch`.
fn set_aside(state_dir: &Path, epoch: i64) -> Result<(PathBuf, Option<PathBuf>), Why> {
    let dir = state_dir.join(JOURNAL_DIR);
    let from = dir.join(JOURNAL_FILE);
    let to = dir.join(format!("{JOURNAL_FILE}.{ASIDE}.{epoch}"));
    let mirror_from = state_dir.join(MIRROR_FILE);
    let mirror_to = state_dir.join(format!("{MIRROR_FILE}.{ASIDE}.{epoch}"));
    let has_mirror = taken(&mirror_from);
    if taken(&to) || (has_mirror && taken(&mirror_to)) {
        return Err(Why::AsideTaken);
    }
    fs::rename(&from, &to).map_err(|_| Why::RenameFailed)?;
    if has_mirror && fs::rename(&mirror_from, &mirror_to).is_err() {
        // Put the journal back so the state is as it was found.
        let _ = fs::rename(&to, &from);
        return Err(Why::RenameFailed);
    }
    sync(&dir)?;
    sync(state_dir)?;
    Ok((to, has_mirror.then_some(mirror_to)))
}

/// Looks at the legacy journal in `state_dir` (owned by `me`) and, if it is
/// settled, sets it aside under `epoch`. See the module documentation.
#[must_use]
pub fn fence(state_dir: &Path, me: u32, epoch: i64) -> Fence {
    let (legacy, engine) = match marks(state_dir, me) {
        Ok(m) => m,
        Err(()) => return refused(Why::Unreadable),
    };
    if legacy && engine {
        return refused(Why::Unreadable);
    }
    if !legacy {
        return Fence::Clear;
    }
    if let Some(done) = finish_half_move(state_dir, me) {
        return done;
    }
    let journal = match Journal::open(state_dir, me) {
        Ok(j) => j,
        Err(JournalError::MirrorStale) => return refused(Why::MirrorMissing),
        Err(
            JournalError::Damaged(_)
            | JournalError::HeadWentBackwards
            | JournalError::Forked
            | JournalError::MirrorDamaged,
        ) => return refused(Why::Damaged),
        Err(_) => return refused(Why::Unreadable),
    };
    let unsettled: Vec<u64> = journal.unsettled().iter().map(|u| u.seq).collect();
    if !unsettled.is_empty() {
        return Fence::Refused {
            why: Why::Unsettled,
            unsettled,
        };
    }
    let entries = journal.entries().len() as u64;
    // Release the lock and the file before they are renamed.
    drop(journal);
    match set_aside(state_dir, epoch) {
        Ok((journal, mirror)) => Fence::MovedAside {
            entries,
            journal,
            mirror,
        },
        Err(why) => refused(why),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::peer::current_uid;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("saw-fence-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(JOURNAL_DIR)).unwrap();
        for d in [dir.clone(), dir.join(JOURNAL_DIR)] {
            fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
        }
        dir
    }

    fn private_file(path: &Path, text: &str) {
        fs::write(path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    /// A crash between the two renames of a set-aside left the journal
    /// moved and its mirror in place. The next start finishes the move
    /// under the same epoch instead of calling the state damaged (#538).
    #[test]
    fn regression_538_fence_finishes_a_half_done_set_aside() {
        let dir = scratch("half");
        let aside = dir
            .join(JOURNAL_DIR)
            .join(format!("{JOURNAL_FILE}.{ASIDE}.41"));
        private_file(&aside, "line one\nline two\n");
        private_file(
            &dir.join(MIRROR_FILE),
            &format!("{}\n2\n", super::super::MIRROR_MAGIC),
        );
        let got = fence(&dir, current_uid(), 99);
        let mirror_to = dir.join(format!("{MIRROR_FILE}.{ASIDE}.41"));
        assert_eq!(
            got,
            Fence::MovedAside {
                entries: 2,
                journal: aside,
                mirror: Some(mirror_to.clone()),
            }
        );
        assert!(!taken(&dir.join(MIRROR_FILE)));
        assert!(taken(&mirror_to));
        // The next start sees nothing of the old format.
        assert_eq!(fence(&dir, current_uid(), 100), Fence::Clear);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A legacy mirror with no journal and no half-done set-aside is still
    /// refused, never set aside.
    #[test]
    fn regression_538_fence_refuses_a_lone_mirror_with_no_set_aside() {
        let dir = scratch("lone");
        private_file(
            &dir.join(MIRROR_FILE),
            &format!("{}\n2\n", super::super::MIRROR_MAGIC),
        );
        assert!(matches!(
            fence(&dir, current_uid(), 7),
            Fence::Refused { .. }
        ));
        assert!(taken(&dir.join(MIRROR_FILE)));
        let _ = fs::remove_dir_all(&dir);
    }
}
