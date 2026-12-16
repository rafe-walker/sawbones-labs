//! The `sysfs` link (`docs/driver-contract.md`, 3.1): the daemon reads one
//! kernel attribute file for a driver, which never holds a descriptor for the
//! directory.
//!
//! What stands between a driver's `read_sysfs` call and the file, in order:
//!
//! 1. the attribute name must be on the admitted manifest's `sysfs` list (the
//!    broker checks that, in [`crate::broker`]) and a plain file name
//!    ([`sawbones_driver_protocol::valid_sysfs_attribute`]): no separator, no
//!    `.` or `..`, so an absolute name or a `..` never reaches the file
//!    system. A link made with [`SysfsLink::tree`] takes a relative path of
//!    such names ([`sawbones_driver_protocol::valid_sysfs_path`]) and nothing
//!    else: still no `..`, no absolute name, no empty part;
//! 2. the directory is the configured one, resolved to its real path on
//!    every read (so `/sys/class/hwmon/hwmon3`, itself a link, is read where
//!    it points) and opened once as a directory descriptor;
//! 3. on Linux the attribute is opened with `openat2(RESOLVE_BENEATH |
//!    RESOLVE_NO_MAGICLINKS)` relative to that descriptor, so the kernel
//!    itself refuses any path, link or `..` that leaves the directory; a
//!    link that stays inside is followed. Where `openat2` is not there
//!    (kernel before 5.6, or a platform that is not Linux) the fallback
//!    resolves the name with `canonicalize` and refuses anything whose real
//!    path is not under the directory. That check has a gap between the check
//!    and the open that `openat2` does not: a process able to swap a link
//!    inside the directory in that moment could win it. Under `/sys` nothing
//!    but the kernel makes links, so the gap is not reachable on the real
//!    bench; the daemon's own tests do not rely on it;
//! 4. only a regular file is read (a FIFO would block and a device node
//!    could have effects), and the read is bounded
//!    ([`sawbones_instrument::sysfs::read_bounded`]): a file longer than
//!    [`sawbones_instrument::sysfs::ATTR_MAX_BYTES`] is a failure, never a
//!    value cut short.
//!
//! The daemon sends no path back: an error names nothing but what went
//! wrong.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use sawbones_driver_protocol::{valid_sysfs_attribute, valid_sysfs_path};
use sawbones_instrument::sysfs::read_bounded;

/// Why a sysfs read was refused: the text the driver is told, and, when the
/// kernel said no, the symbolic errno (`EXDEV`, `ELOOP`) for the host's log
/// (#666). The errno is never sent to the driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SysfsRefusal {
    /// The reason text, as sent to the driver.
    pub reason: &'static str,
    /// The symbolic errno behind the refusal, when there is one.
    pub errno: Option<&'static str>,
}

impl SysfsRefusal {
    /// A refusal the host decided itself, with no errno behind it.
    pub const fn host(reason: &'static str) -> Self {
        Self {
            reason,
            errno: None,
        }
    }
}

/// The outcome of one attribute read.
#[derive(Debug, PartialEq, Eq)]
pub enum SysfsRead {
    /// The bytes, at most the attribute limit.
    Data(Vec<u8>),
    /// There is no such attribute (or no such directory).
    Absent,
    /// The name or a link in it would leave the directory, or the name is not
    /// a plain file name. Counts as a refusal.
    Refused(SysfsRefusal),
    /// The read failed (the device stopped answering, the file is not a
    /// regular file or is longer than the limit).
    Failed(String),
}

/// A directory the daemon reads attributes from for one driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysfsLink {
    dir: PathBuf,
    /// Whether a name may be a relative path of plain names (`/sys` or
    /// `/proc` for the brain) and not only one file name.
    tree: bool,
}

impl SysfsLink {
    /// A link to `dir`. Nothing is opened yet: the directory is resolved on
    /// every read, so an unplugged device is `Absent` and a replugged one is
    /// found again.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            tree: false,
        }
    }

    /// A link to the tree under `root` (the Pi's `/sys` or `/proc`, or a
    /// directory shaped like one): a name may be a relative path of plain
    /// names, such as `class/thermal/thermal_zone0/temp`. Everything else is
    /// as for [`SysfsLink::new`]: the manifest must list the path, the read
    /// is `openat2` with `RESOLVE_BENEATH` under `root` (a link that leaves
    /// the root is refused, one that stays inside is followed, as the
    /// kernel's own `class/` links are), only a regular file is read, and the
    /// read is bounded.
    pub fn tree(root: impl Into<PathBuf>) -> Self {
        Self {
            dir: root.into(),
            tree: true,
        }
    }

    /// Reads attribute `name`.
    pub fn read(&self, name: &str) -> SysfsRead {
        let ok = if self.tree {
            valid_sysfs_path(name)
        } else {
            valid_sysfs_attribute(name)
        };
        if !ok {
            return SysfsRead::Refused(SysfsRefusal::host(
                "attribute name is not a plain file name",
            ));
        }
        let real = match fs::canonicalize(&self.dir) {
            Ok(p) => p,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return SysfsRead::Absent,
            Err(e) => return SysfsRead::Failed(format!("directory: {}", e.kind())),
        };
        #[cfg(target_os = "linux")]
        match beneath(&real, name) {
            Beneath::Done(r) => return r,
            Beneath::NoOpenat2 => {}
        }
        canonical_fallback(&real, name)
    }
}

/// How many times an `openat2` that the kernel answers with EAGAIN (a rename
/// or mount raced the lookup) is tried before it counts as a failure.
#[cfg(target_os = "linux")]
const OPENAT2_TRIES: u32 = 8;

/// What the `openat2` route came to.
#[cfg(target_os = "linux")]
enum Beneath {
    Done(SysfsRead),
    /// The kernel has no `openat2`.
    NoOpenat2,
}

#[cfg(target_os = "linux")]
fn beneath(real: &Path, name: &str) -> Beneath {
    use rustix::fs::{openat2, Mode, OFlags, ResolveFlags};
    use rustix::io::Errno;

    let dirfd = match rustix::fs::open(
        real,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Beneath::Done(SysfsRead::Absent),
        Err(e) => {
            return Beneath::Done(SysfsRead::Failed(format!(
                "directory: {}",
                io::Error::from(e).kind()
            )))
        }
    };
    // NONBLOCK so that opening a FIFO that slipped in cannot hang; the file
    // type is checked before anything is read.
    // EAGAIN: with RESOLVE_BENEATH the kernel gives up a lookup that walks
    // `..` (a link such as ../../devices/...) when any rename or mount
    // happens on the system meanwhile, and asks the caller to retry (#629:
    // seen in CI under parallel tests). A few retries, then it is a failure.
    let mut tries = 0;
    let opened = loop {
        tries += 1;
        match openat2(
            &dirfd,
            name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_MAGICLINKS,
        ) {
            Err(Errno::AGAIN) if tries < OPENAT2_TRIES => continue,
            other => break other,
        }
    };
    match opened {
        Ok(fd) => Beneath::Done(read_regular(fs::File::from(fd))),
        Err(Errno::NOSYS) => Beneath::NoOpenat2,
        Err(Errno::NOENT) => Beneath::Done(SysfsRead::Absent),
        // RESOLVE_BENEATH: a path, link or `..` that leaves the directory.
        // ELOOP: a magic link, or a loop of links.
        Err(e @ (Errno::XDEV | Errno::LOOP)) => Beneath::Done(SysfsRead::Refused(SysfsRefusal {
            reason: "attribute resolves outside the directory",
            errno: Some(if e == Errno::XDEV { "EXDEV" } else { "ELOOP" }),
        })),
        Err(e) => Beneath::Done(SysfsRead::Failed(format!(
            "open: {}",
            io::Error::from(e).kind()
        ))),
    }
}

/// The fallback: canonicalise, then refuse anything outside `real`. See the
/// module note for its limit.
fn canonical_fallback(real: &Path, name: &str) -> SysfsRead {
    let target = match fs::canonicalize(real.join(name)) {
        Ok(p) => p,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return SysfsRead::Absent,
        Err(e) => return SysfsRead::Failed(format!("open: {}", e.kind())),
    };
    if !target.starts_with(real) {
        return SysfsRead::Refused(SysfsRefusal::host(
            "attribute resolves outside the directory",
        ));
    }
    match fs::File::open(&target) {
        Ok(f) => read_regular(f),
        Err(e) if e.kind() == io::ErrorKind::NotFound => SysfsRead::Absent,
        Err(e) => SysfsRead::Failed(format!("open: {}", e.kind())),
    }
}

fn read_regular(file: fs::File) -> SysfsRead {
    match file.metadata() {
        Ok(m) if m.is_file() => {}
        Ok(_) => return SysfsRead::Failed("not a regular file".into()),
        Err(e) => return SysfsRead::Failed(format!("stat: {}", e.kind())),
    }
    match read_bounded(file) {
        Ok(bytes) => SysfsRead::Data(bytes),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            SysfsRead::Failed("attribute is longer than the limit".into())
        }
        Err(e) => SysfsRead::Failed(format!("read: {}", e.kind())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sawbones_instrument::sysfs::ATTR_MAX_BYTES;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("saw-sysfs-link-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reads_an_attribute_and_reports_a_missing_one_as_absent() {
        let root = scratch("read");
        fs::write(root.join("name"), "powerz\n").unwrap();
        let link = SysfsLink::new(&root);
        assert_eq!(link.read("name"), SysfsRead::Data(b"powerz\n".to_vec()));
        assert_eq!(link.read("in0_input"), SysfsRead::Absent);
        assert_eq!(
            SysfsLink::new(root.join("gone")).read("name"),
            SysfsRead::Absent
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_name_that_is_not_plain_never_reaches_the_file_system() {
        let root = scratch("names");
        fs::create_dir_all(root.join("dev")).unwrap();
        fs::write(root.join("secret"), "x").unwrap();
        fs::write(root.join("dev/name"), "x").unwrap();
        let link = SysfsLink::new(root.join("dev"));
        for bad in [
            "..",
            ".",
            "../secret",
            "/etc/passwd",
            "/",
            "",
            "a/b",
            "a\\b",
            "name\0",
            "sub/../name",
        ] {
            assert!(
                matches!(link.read(bad), SysfsRead::Refused(_)),
                "{bad:?} must be refused"
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn regression_534_a_tree_link_reads_listed_paths_and_never_leaves_its_root() {
        let root = scratch("tree");
        fs::create_dir_all(root.join("sys/devices/virtual/thermal/zone0")).unwrap();
        fs::create_dir_all(root.join("sys/class/thermal")).unwrap();
        fs::write(
            root.join("sys/devices/virtual/thermal/zone0/temp"),
            "48312\n",
        )
        .unwrap();
        fs::write(root.join("secret"), "outside\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            // The kernel's own shape: a class entry is a relative link to the
            // device, inside the root, and is followed.
            symlink(
                "../../devices/virtual/thermal/zone0",
                root.join("sys/class/thermal/zone0"),
            )
            .unwrap();
            // A link out of the root is not.
            symlink("../../../secret", root.join("sys/class/thermal/out")).unwrap();
        }
        let link = SysfsLink::tree(root.join("sys"));
        #[cfg(unix)]
        {
            assert_eq!(
                link.read("class/thermal/zone0/temp"),
                SysfsRead::Data(b"48312\n".to_vec())
            );
            assert!(matches!(
                link.read("class/thermal/out"),
                SysfsRead::Refused(_)
            ));
        }
        assert_eq!(
            link.read("devices/virtual/thermal/zone0/temp"),
            SysfsRead::Data(b"48312\n".to_vec())
        );
        assert_eq!(link.read("class/thermal/nope/temp"), SysfsRead::Absent);
        // Not a path of plain names: never reaches the file system.
        for bad in [
            "..",
            "../secret",
            "devices/../../secret",
            "/etc/passwd",
            "/devices",
            "devices//virtual",
            "devices/",
            "a\\b",
            "",
            "a/b/c/d/e/f/g",
        ] {
            assert!(
                matches!(link.read(bad), SysfsRead::Refused(_)),
                "{bad:?} must be refused"
            );
        }
        // A link to one device directory still takes plain names only.
        assert!(matches!(
            SysfsLink::new(root.join("sys")).read("devices/virtual"),
            SysfsRead::Refused(_)
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_link_that_leaves_the_directory_is_refused_and_one_inside_is_followed() {
        use std::os::unix::fs::symlink;
        let root = scratch("links");
        fs::create_dir_all(root.join("dev")).unwrap();
        fs::write(root.join("secret"), "outside").unwrap();
        fs::write(root.join("dev/real"), "inside").unwrap();
        symlink("../secret", root.join("dev/up")).unwrap();
        symlink(root.join("secret"), root.join("dev/abs")).unwrap();
        symlink(&root, root.join("dev/dir")).unwrap();
        symlink("real", root.join("dev/alias")).unwrap();
        symlink("nowhere", root.join("dev/dangling")).unwrap();
        let link = SysfsLink::new(root.join("dev"));
        for escape in ["up", "abs", "dir"] {
            assert!(
                matches!(link.read(escape), SysfsRead::Refused(_)),
                "{escape} leaves the directory"
            );
        }
        assert_eq!(link.read("alias"), SysfsRead::Data(b"inside".to_vec()));
        assert_eq!(link.read("dangling"), SysfsRead::Absent);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn regression_666_a_refused_read_names_the_errno_and_a_host_refusal_has_none() {
        use std::os::unix::fs::symlink;
        let root = scratch("errno");
        fs::create_dir_all(root.join("dev")).unwrap();
        fs::write(root.join("secret"), "outside").unwrap();
        symlink("../secret", root.join("dev/up")).unwrap();
        let link = SysfsLink::new(root.join("dev"));
        match link.read("up") {
            SysfsRead::Refused(r) => {
                assert_eq!(r.errno, Some("EXDEV"));
                assert_eq!(r.reason, "attribute resolves outside the directory");
            }
            other => panic!("{other:?}"),
        }
        match link.read("../secret") {
            SysfsRead::Refused(r) => assert_eq!(r.errno, None),
            other => panic!("{other:?}"),
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_that_is_itself_a_link_is_read_where_it_points() {
        use std::os::unix::fs::symlink;
        let root = scratch("dirlink");
        fs::create_dir_all(root.join("devices/hwmon3")).unwrap();
        fs::write(root.join("devices/hwmon3/name"), "sht4x\n").unwrap();
        fs::create_dir_all(root.join("class")).unwrap();
        symlink("../devices/hwmon3", root.join("class/hwmon3")).unwrap();
        let link = SysfsLink::new(root.join("class/hwmon3"));
        assert_eq!(link.read("name"), SysfsRead::Data(b"sht4x\n".to_vec()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_file_over_the_limit_fails_and_one_at_the_limit_is_read() {
        let root = scratch("big");
        fs::write(root.join("at"), vec![b'1'; ATTR_MAX_BYTES as usize]).unwrap();
        fs::write(root.join("over"), vec![b'1'; ATTR_MAX_BYTES as usize + 1]).unwrap();
        let link = SysfsLink::new(&root);
        assert!(matches!(link.read("at"), SysfsRead::Data(d) if d.len() as u64 == ATTR_MAX_BYTES));
        assert!(matches!(link.read("over"), SysfsRead::Failed(_)));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_directory_in_the_place_of_an_attribute_is_not_read() {
        let root = scratch("isdir");
        fs::create_dir_all(root.join("device")).unwrap();
        let link = SysfsLink::new(&root);
        assert!(matches!(link.read("device"), SysfsRead::Failed(_)));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_fallback_refuses_what_openat2_refuses() {
        use std::os::unix::fs::symlink;
        let root = scratch("fallback");
        fs::create_dir_all(root.join("dev")).unwrap();
        fs::write(root.join("secret"), "outside").unwrap();
        fs::write(root.join("dev/real"), "inside").unwrap();
        symlink("../secret", root.join("dev/up")).unwrap();
        symlink("real", root.join("dev/alias")).unwrap();
        let real = fs::canonicalize(root.join("dev")).unwrap();
        assert!(matches!(
            canonical_fallback(&real, "up"),
            SysfsRead::Refused(_)
        ));
        assert_eq!(
            canonical_fallback(&real, "alias"),
            SysfsRead::Data(b"inside".to_vec())
        );
        assert_eq!(canonical_fallback(&real, "none"), SysfsRead::Absent);
        fs::remove_dir_all(root).unwrap();
    }
}
