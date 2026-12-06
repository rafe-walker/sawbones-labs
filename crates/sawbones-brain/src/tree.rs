//! Where the brain's files are read from: a directory tree on this machine
//! (the tests, and the in-process reader), or the same tree seen through a
//! driver program's `sysfs` link, where the daemon opens every file.
//!
//! A [`Tree`] answers one question: the bytes of a file at a relative path
//! of plain names, at most the attribute limit. It cannot list a directory,
//! so the brain finds the hwmon node it wants by looking at `hwmon0` to
//! `hwmon15` in turn (a Pi has a handful).

use std::path::PathBuf;
use std::rc::Rc;

use sawbones_instrument::sysfs::{AttrSource, SysfsDir};
use sawbones_instrument::InstrumentError;

/// How many `class/hwmon/hwmonN` nodes are looked at. The driver's manifest
/// lists the same range, so the daemon's list and this constant move together.
pub const HWMON_NODES: u32 = 16;

/// One root (`/sys` or `/proc`, or a directory shaped like one).
#[derive(Clone)]
pub enum Tree {
    /// A directory on this machine.
    Path(PathBuf),
    /// The same tree through a `sysfs` link: a name is a relative path.
    Source(Rc<dyn AttrSource>),
}

impl std::fmt::Debug for Tree {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Tree::Path(p) => f.debug_tuple("Path").field(p).finish(),
            Tree::Source(_) => f.write_str("Source(..)"),
        }
    }
}

impl PartialEq for Tree {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Tree::Path(a), Tree::Path(b)) => a == b,
            (Tree::Source(a), Tree::Source(b)) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl Eq for Tree {}

impl Tree {
    /// The directory at `rel` (`/`-joined plain names, empty for the root).
    pub(crate) fn dir(&self, rel: &str) -> Dir {
        Dir {
            tree: self.clone(),
            rel: rel.to_owned(),
        }
    }

    /// Whether the directory `rel` is there: a directory on this machine, or,
    /// through a link (which cannot list), one whose `probe` file answers.
    pub(crate) fn dir_exists(&self, rel: &str, probe: &str) -> bool {
        match self {
            Tree::Path(root) => root.join(rel).is_dir(),
            Tree::Source(_) => !matches!(
                self.dir(rel).read_bytes(probe),
                Err(InstrumentError::Absent(_))
            ),
        }
    }

    /// Every `class/hwmon/hwmonN` that answers, N from 0, with its `name`
    /// (one read each: a poll looks at the list once, not once per name it
    /// wants).
    pub(crate) fn hwmon_nodes(&self) -> Vec<(Dir, String)> {
        (0..HWMON_NODES)
            .filter_map(|n| {
                let dir = self.dir(&format!("class/hwmon/hwmon{n}"));
                let raw = dir.read_bytes("name").ok()?;
                let name = String::from_utf8(raw).ok()?.trim().to_owned();
                Some((dir, name))
            })
            .collect()
    }
}

/// A directory of a [`Tree`].
#[derive(Clone)]
pub(crate) struct Dir {
    tree: Tree,
    rel: String,
}

impl Dir {
    /// Reads attribute `attr` of this directory, as
    /// [`SysfsDir::read_bytes`] does.
    pub(crate) fn read_bytes(&self, attr: &str) -> Result<Vec<u8>, InstrumentError> {
        match &self.tree {
            Tree::Path(root) => SysfsDir::new(root.join(&self.rel)).read_bytes(attr),
            Tree::Source(source) => {
                if attr.is_empty() || attr.contains(['/', '\\']) || attr == "." || attr == ".." {
                    return Err(InstrumentError::Unsupported(
                        "attribute name is not a plain file name",
                    ));
                }
                let path = if self.rel.is_empty() {
                    attr.to_owned()
                } else {
                    format!("{}/{attr}", self.rel)
                };
                source.read_bytes(&path)
            }
        }
    }

    /// What goes in provenance as this directory: its path on this machine,
    /// or, through a link, its name relative to the root (the daemon's own
    /// directory is not the driver's to know).
    pub(crate) fn label(&self) -> String {
        match &self.tree {
            Tree::Path(root) => root.join(&self.rel).display().to_string(),
            Tree::Source(_) => self.rel.clone(),
        }
    }
}
