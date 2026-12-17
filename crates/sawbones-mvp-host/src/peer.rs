//! Who is on the other end of a socket, and whether the path to it can be
//! trusted. Linux only.
//!
//! - [`peer_uid`] is the one source of a caller's identity: the user id the
//!   kernel recorded when the peer connected (`SO_PEERCRED`). A process
//!   cannot choose it; only root, or a program that is set-user-id to
//!   another user, can differ from the login that started it. That is the
//!   limit of what this identifies, and it is the right one for "each
//!   principal is its own Unix user" (design section 3).
//! - [`check_dir_chain`] is the check the daemon makes on the directories
//!   above its socket and its state, in the way the serial sender checks the
//!   files it trusts: no link anywhere in the path, every directory owned by
//!   root or by the daemon's own user, none writable by group or others
//!   (a sticky world-writable directory such as `/tmp` is refused too), and
//!   none carrying an access control list. A directory that anyone else can
//!   write into is one where they can swap the socket for their own.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

/// This process's real user id.
#[must_use]
pub fn current_uid() -> u32 {
    #[cfg(target_os = "linux")]
    {
        rustix::process::getuid().as_raw()
    }
    #[cfg(not(target_os = "linux"))]
    {
        u32::MAX
    }
}

/// The user id of the process on the other end of `stream`, as the kernel
/// recorded it at connect time.
///
/// # Errors
///
/// An I/O error from the kernel, or `Unsupported` off Linux.
pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    #[cfg(target_os = "linux")]
    {
        let cred = rustix::net::sockopt::socket_peercred(stream).map_err(io::Error::from)?;
        Ok(cred.uid.as_raw())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = stream;
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// Why a path was refused. Host-written, no path text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PathProblem {
    /// Not absolute, or has a `..` or `.` component.
    #[error("the path is not an absolute path in plain form")]
    NotPlain,
    /// A component could not be looked at.
    #[error("a directory in the path could not be looked at")]
    Unreadable,
    /// A component is a symbolic link.
    #[error("a directory in the path is a symbolic link")]
    Link,
    /// A component that should be a directory is not one.
    #[error("a component of the path is not a directory")]
    NotDirectory,
    /// A directory is owned by someone other than root or the daemon's user.
    #[error("a directory in the path is owned by a user other than root or the daemon's")]
    Owner,
    /// A directory is writable by group or others.
    #[error("a directory in the path is writable by its group or by others")]
    Writable,
    /// A directory carries an access control list.
    #[error("a directory in the path carries an access control list")]
    Acl,
    /// Something in the state tree has a group or other permission bit, or
    /// is not owned by the daemon's user, or is a link or a special file.
    #[error("something in the state directory is reachable by group or others, or is not the daemon's own regular file or directory")]
    StateReachable,
    /// The state tree has more entries than the check will walk.
    #[error("the state directory holds more entries than the daemon will check")]
    StateTooBig,
}

/// What [`check_dir_chain`] needs to know about one directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirFacts {
    /// Owner.
    pub uid: u32,
    /// Permission bits.
    pub mode: u32,
    /// Whether it is a directory (not following a link).
    pub is_dir: bool,
    /// Whether it is a symbolic link.
    pub is_link: bool,
    /// Whether it has an access ACL.
    pub acl: bool,
}

/// The decision, with no I/O, for a directory chain from the innermost
/// directory outwards.
///
/// # Errors
///
/// The first [`PathProblem`] found, innermost first.
pub fn decide_chain(my_uid: u32, chain: &[DirFacts]) -> Result<(), PathProblem> {
    if chain.is_empty() {
        return Err(PathProblem::Unreadable);
    }
    for d in chain {
        if d.is_link {
            return Err(PathProblem::Link);
        }
        if !d.is_dir {
            return Err(PathProblem::NotDirectory);
        }
        if d.uid != 0 && d.uid != my_uid {
            return Err(PathProblem::Owner);
        }
        if d.mode & 0o022 != 0 {
            return Err(PathProblem::Writable);
        }
        if d.acl {
            return Err(PathProblem::Acl);
        }
    }
    Ok(())
}

fn facts(path: &Path) -> Result<DirFacts, PathProblem> {
    let m = fs::symlink_metadata(path).map_err(|_| PathProblem::Unreadable)?;
    let t = m.file_type();
    Ok(DirFacts {
        uid: m.uid(),
        mode: m.mode() & 0o7777,
        is_dir: t.is_dir(),
        is_link: t.is_symlink(),
        acl: has_access_acl(path)?,
    })
}

#[cfg(target_os = "linux")]
fn has_access_acl(path: &Path) -> Result<bool, PathProblem> {
    access_acl(path).map_err(|_| PathProblem::Unreadable)
}

/// Why an ACL query failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AclError {
    /// Nothing is at the path (ENOENT): it was removed or renamed away.
    Gone,
    /// Any other failure.
    Unreadable,
}

#[cfg(target_os = "linux")]
fn access_acl(path: &Path) -> Result<bool, AclError> {
    use rustix::io::Errno;
    match rustix::fs::lgetxattr_query(path, "system.posix_acl_access") {
        Ok(_) => Ok(true),
        Err(Errno::NODATA | Errno::NOTSUP) => Ok(false),
        Err(Errno::NOENT) => Err(AclError::Gone),
        Err(_) => Err(AclError::Unreadable),
    }
}

#[cfg(not(target_os = "linux"))]
fn access_acl(_path: &Path) -> Result<bool, AclError> {
    Ok(false)
}

#[cfg(not(target_os = "linux"))]
fn has_access_acl(_path: &Path) -> Result<bool, PathProblem> {
    Ok(false)
}

/// Checks `dir` and every directory above it. `dir` must be given in its
/// real form: no `.` or `..`, and no component a link (it is not resolved
/// for the caller, because a path that resolves differently from how it is
/// written is exactly the surprise to refuse).
///
/// # Errors
///
/// The first [`PathProblem`] found.
pub fn check_dir_chain(dir: &Path, my_uid: u32) -> Result<(), PathProblem> {
    if !dir.is_absolute()
        || dir.components().any(|c| {
            matches!(
                c,
                std::path::Component::CurDir | std::path::Component::ParentDir
            )
        })
    {
        return Err(PathProblem::NotPlain);
    }
    let chain: Vec<PathBuf> = dir.ancestors().map(Path::to_path_buf).collect();
    let mut all = Vec::with_capacity(chain.len());
    for p in &chain {
        all.push(facts(p)?);
    }
    decide_chain(my_uid, &all)
}

/// The most entries [`check_state_tree`] will look at.
pub const STATE_TREE_MAX: usize = 200_000;

/// Checks that nothing in the state tree under `dir` (the directory itself,
/// every directory and every file, links not followed) is reachable by group
/// or others, is owned by anyone but `my_uid`, is a link or is a special
/// file. The state directory holds raw serial captures and the outbox, which
/// are outside text: with `Group=sawbones-mcp` its group is the logins'
/// group, so a single mode bit is all that would keep them out. The daemon
/// refuses to start, and stops, rather than serve with such a bit set.
///
/// # Errors
///
/// [`PathProblem::StateReachable`], [`PathProblem::StateTooBig`] or
/// [`PathProblem::Unreadable`].
pub fn check_state_tree(dir: &Path, my_uid: u32) -> Result<(), PathProblem> {
    let mut seen = 0usize;
    walk_state(dir, my_uid, &mut seen, true)
}

/// Whether an error says the entry is gone. The daemon's own writers make a
/// file under a temporary name and rename it, and remove old files, while the
/// walk runs (#680): an entry that was listed and has since vanished is
/// nothing to refuse. Only the top directory itself must exist.
fn vanished(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound
}

/// How often one path is checked again when it was replaced while being
/// checked, before the walk gives up and refuses (fails closed).
const REPLACED_TRIES: usize = 8;

/// What checking one entry found.
enum Walked {
    /// Checked, or gone.
    Done,
    /// Something else now stands at the path (a rename over it between its
    /// metadata and its ACL query): check it again from the start.
    Replaced,
}

fn walk_state(path: &Path, my_uid: u32, seen: &mut usize, is_top: bool) -> Result<(), PathProblem> {
    for _ in 0..REPLACED_TRIES {
        if let Walked::Done = walk_one(path, my_uid, seen, is_top)? {
            return Ok(());
        }
    }
    Err(PathProblem::Unreadable)
}

fn walk_one(
    path: &Path,
    my_uid: u32,
    seen: &mut usize,
    is_top: bool,
) -> Result<Walked, PathProblem> {
    *seen += 1;
    if *seen > STATE_TREE_MAX {
        return Err(PathProblem::StateTooBig);
    }
    let m = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if !is_top && vanished(&e) => return Ok(Walked::Done),
        Err(_) => return Err(PathProblem::Unreadable),
    };
    let t = m.file_type();
    if m.uid() != my_uid || m.mode() & 0o077 != 0 || !(t.is_dir() || t.is_file()) {
        return Err(PathProblem::StateReachable);
    }
    match access_acl(path) {
        Ok(false) => {}
        Ok(true) => return Err(PathProblem::Acl),
        // The entry went between the metadata and the ACL query. If nothing
        // is there now it is gone; if something new is there (a rename over
        // it, #680), that new entry is checked again from the start.
        Err(AclError::Gone) if !is_top => {
            return match fs::symlink_metadata(path) {
                Err(e) if vanished(&e) => Ok(Walked::Done),
                Ok(_) => Ok(Walked::Replaced),
                Err(_) => Err(PathProblem::Unreadable),
            };
        }
        Err(_) => return Err(PathProblem::Unreadable),
    }
    if t.is_dir() {
        let entries = match fs::read_dir(path) {
            Ok(r) => r,
            Err(e) if !is_top && vanished(&e) => return Ok(Walked::Done),
            Err(_) => return Err(PathProblem::Unreadable),
        };
        for entry in entries {
            match entry {
                Ok(entry) => walk_state(&entry.path(), my_uid, seen, false)?,
                Err(e) if vanished(&e) => {}
                Err(_) => return Err(PathProblem::Unreadable),
            }
        }
    }
    Ok(Walked::Done)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(uid: u32, mode: u32) -> DirFacts {
        DirFacts {
            uid,
            mode,
            is_dir: true,
            is_link: false,
            acl: false,
        }
    }

    #[test]
    fn a_chain_of_root_and_own_directories_passes() {
        assert_eq!(
            decide_chain(900, &[d(900, 0o711), d(0, 0o755), d(0, 0o755)]),
            Ok(())
        );
        assert_eq!(decide_chain(900, &[d(900, 0o700)]), Ok(()));
    }

    #[test]
    fn each_refusal_is_its_own_problem() {
        let mut link = d(0, 0o755);
        link.is_link = true;
        link.is_dir = false;
        let mut file = d(0, 0o755);
        file.is_dir = false;
        let mut acl = d(0, 0o755);
        acl.acl = true;
        for (chain, want) in [
            (vec![link], PathProblem::Link),
            (vec![file], PathProblem::NotDirectory),
            (vec![d(1234, 0o755)], PathProblem::Owner),
            (vec![d(0, 0o775)], PathProblem::Writable),
            (vec![d(0, 0o757)], PathProblem::Writable),
            // Sticky and world-writable, like /tmp: refused.
            (vec![d(0, 0o1777)], PathProblem::Writable),
            (vec![acl], PathProblem::Acl),
            (vec![], PathProblem::Unreadable),
            // A bad directory far up the chain counts.
            (
                vec![d(900, 0o700), d(0, 0o755), d(5, 0o755)],
                PathProblem::Owner,
            ),
        ] {
            assert_eq!(decide_chain(900, &chain), Err(want));
        }
    }

    #[test]
    fn the_real_checker_refuses_tmp_relative_and_dotdot_and_a_link() {
        let me = current_uid();
        assert_eq!(
            check_dir_chain(Path::new("/tmp"), me),
            Err(PathProblem::Writable)
        );
        assert_eq!(
            check_dir_chain(Path::new("relative"), me),
            Err(PathProblem::NotPlain)
        );
        assert_eq!(
            check_dir_chain(Path::new("/usr/../etc"), me),
            Err(PathProblem::NotPlain)
        );
        assert_eq!(
            check_dir_chain(Path::new("/nonexistent-dir-x"), me),
            Err(PathProblem::Unreadable)
        );
        let base = std::env::temp_dir().join(format!("peer-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let link = base.join("l");
        std::os::unix::fs::symlink("/usr", &link).unwrap();
        // /tmp is refused first when it is the base; the link itself is a
        // link whatever the base is, so look at it directly.
        let f = facts(&link).unwrap();
        assert!(f.is_link);
        let _ = fs::remove_dir_all(&base);
    }

    fn state_scratch(tag: &str) -> PathBuf {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/peer-tests")
            .join(format!("{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn review_369_4_a_state_tree_with_a_group_or_other_bit_anywhere_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let me = current_uid();
        let root = state_scratch("tree");
        let sub = root.join("outbox");
        fs::create_dir(&sub).unwrap();
        let file = sub.join("seg-0");
        fs::write(&file, b"x").unwrap();
        for p in [&root, &sub] {
            fs::set_permissions(p, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(check_state_tree(&root, me), Ok(()), "positive control");
        for (target, mode) in [
            (&root, 0o750),
            (&root, 0o701),
            (&sub, 0o710),
            (&file, 0o640),
            (&file, 0o604),
        ] {
            let was = fs::metadata(target).unwrap().permissions().mode() & 0o7777;
            fs::set_permissions(target, fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(
                check_state_tree(&root, me),
                Err(PathProblem::StateReachable),
                "{target:?} at {mode:o}"
            );
            fs::set_permissions(target, fs::Permissions::from_mode(was)).unwrap();
        }
        // A link inside the tree is refused, and so is a foreign owner.
        std::os::unix::fs::symlink("/usr", sub.join("l")).unwrap();
        assert_eq!(
            check_state_tree(&root, me),
            Err(PathProblem::StateReachable)
        );
        fs::remove_file(sub.join("l")).unwrap();
        assert_eq!(
            check_state_tree(&root, me.wrapping_add(1)),
            Err(PathProblem::StateReachable)
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// #680: the daemon's own writers rename and remove files in the state
    /// directory while the sweep walks it. An entry that vanishes between the
    /// listing and the look is not a reason to stop the daemon.
    #[test]
    fn regression_680_a_file_renamed_or_removed_during_the_walk_is_not_a_problem() {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let me = current_uid();
        let root = state_scratch("churn");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let sub = root.join("sub");
        fs::create_dir(&sub).unwrap();
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        // Two writers, as the daemon has (latch, handles, config): names are
        // removed, and new files are renamed over names the walk has listed.
        let churn: Vec<_> = (0..2u64)
            .map(|w| {
                let (root, sub, stop) = (root.clone(), sub.clone(), Arc::clone(&stop));
                std::thread::spawn(move || {
                    let mut n = w * 3;
                    while !stop.load(Ordering::Relaxed) {
                        n += 1;
                        for dir in [&root, &sub] {
                            let tmp = dir.join(format!("f{}-{w}.tmp", n % 7));
                            let _ = fs::remove_file(&tmp);
                            let _ = fs::OpenOptions::new()
                                .write(true)
                                .create_new(true)
                                .mode(0o600)
                                .open(&tmp);
                            let _ = fs::rename(&tmp, dir.join(format!("f{}", n % 5)));
                            let _ = fs::remove_file(dir.join(format!("f{}", (n + 2) % 5)));
                        }
                    }
                })
            })
            .collect();
        let mut bad = None;
        for _ in 0..20_000 {
            if let Err(e) = check_state_tree(&root, me) {
                bad = Some(e);
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        for c in churn {
            c.join().unwrap();
        }
        let _ = fs::remove_dir_all(&root);
        assert_eq!(bad, None, "a vanished entry stopped the walk");
        // The top directory itself must still exist.
        assert_eq!(
            check_state_tree(&root, me),
            Err(PathProblem::Unreadable),
            "a missing state directory is still refused"
        );
    }

    #[test]
    fn this_process_is_its_own_peer() {
        let (a, b) = UnixStream::pair().unwrap();
        assert_eq!(peer_uid(&a).unwrap(), current_uid());
        assert_eq!(peer_uid(&b).unwrap(), current_uid());
    }
}
