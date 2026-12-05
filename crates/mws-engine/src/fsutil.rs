//! The few file-system checks the file journal needs (Unix only).
//!
//! Ported minimally from S.A.W.'s `peer::check_state_tree` and
//! `store::nofollow`, with two differences: there is no ACL check (it needs
//! extended attributes, which would add a dependency), and a symlink is
//! refused by looking at the path before the open and comparing device and
//! inode with the opened file afterwards, instead of the `O_NOFOLLOW` flag
//! (its value differs per architecture and `libc` is not a dependency).

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// The most entries [`check_state_tree`] walks before it gives up.
pub(crate) const STATE_TREE_MAX: usize = 200_000;

/// Why a state tree was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PathProblem {
    /// Something in the tree is not the host user's, or has a group or
    /// other permission bit, or is not a plain file or directory.
    StateReachable,
    /// The tree has more entries than the check walks.
    StateTooBig,
    /// Something in the tree could not be read.
    Unreadable,
}

/// Every entry under `dir` (and `dir`) must belong to `my_uid`, have no
/// group or other bit, and be a plain file or directory.
pub(crate) fn check_state_tree(dir: &Path, my_uid: u32) -> Result<(), PathProblem> {
    let mut seen = 0usize;
    walk(dir, my_uid, &mut seen)
}

fn walk(path: &Path, my_uid: u32, seen: &mut usize) -> Result<(), PathProblem> {
    *seen += 1;
    if *seen > STATE_TREE_MAX {
        return Err(PathProblem::StateTooBig);
    }
    let m = fs::symlink_metadata(path).map_err(|_| PathProblem::Unreadable)?;
    let t = m.file_type();
    if m.uid() != my_uid || m.mode() & 0o077 != 0 || !(t.is_dir() || t.is_file()) {
        return Err(PathProblem::StateReachable);
    }
    if t.is_dir() {
        for entry in fs::read_dir(path).map_err(|_| PathProblem::Unreadable)? {
            let entry = entry.map_err(|_| PathProblem::Unreadable)?;
            walk(&entry.path(), my_uid, seen)?;
        }
    }
    Ok(())
}

/// Why [`open_regular`] refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpenProblem {
    /// A link, a non-regular file, another user's file, or a file with a
    /// group or other bit.
    Refused,
}

/// Opens an existing file for reading (and appending if `write`), refusing
/// a link and anything that is not a regular file of `me` with no group or
/// other bit. `Ok(None)` if there is no such file.
pub(crate) fn open_regular(path: &Path, me: u32, write: bool) -> Result<Option<File>, OpenProblem> {
    let before = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(OpenProblem::Refused),
    };
    // Refuse a link, FIFO or device before opening it: opening a FIFO
    // without O_NONBLOCK would block for ever.
    if !before.file_type().is_file() {
        return Err(OpenProblem::Refused);
    }
    let f = OpenOptions::new()
        .read(true)
        .append(write)
        .open(path)
        .map_err(|_| OpenProblem::Refused)?;
    let after = f.metadata().map_err(|_| OpenProblem::Refused)?;
    // The path must still be the file that was looked at.
    if after.dev() != before.dev() || after.ino() != before.ino() {
        return Err(OpenProblem::Refused);
    }
    if !after.is_file() || after.uid() != me || after.mode() & 0o077 != 0 {
        return Err(OpenProblem::Refused);
    }
    Ok(Some(f))
}

/// Syncs a directory, so a created or renamed entry is durable.
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir).and_then(|f| f.sync_all())
}
