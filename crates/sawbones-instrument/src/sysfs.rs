//! Reading attribute files the kernel exposes under `/sys`.
//!
//! Every sysfs reader takes its directory as a path, so tests point it at a
//! temporary directory laid out like the real one.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::InstrumentError;

/// Most bytes read from one attribute file. Real attributes are a line.
pub const ATTR_MAX_BYTES: u64 = 4096;

/// Where a [`SysfsDir`] gets attribute bytes when it is not a directory on
/// this machine's own file system: a driver program has no file system, and
/// reads each attribute through the daemon (`docs/driver-contract.md`, 3.1,
/// the `sysfs` link). The daemon opens the file, so the same bounds hold.
pub trait AttrSource {
    /// Reads one attribute, at most [`ATTR_MAX_BYTES`], as
    /// [`SysfsDir::read_bytes`] does: a missing attribute is
    /// [`InstrumentError::Absent`], a failure to read it
    /// [`InstrumentError::Io`]. `attr` is a plain file name.
    ///
    /// # Errors
    ///
    /// As above.
    fn read_bytes(&self, attr: &str) -> Result<Vec<u8>, InstrumentError>;

    /// Whether an attribute exists.
    fn has(&self, attr: &str) -> bool;

    /// The last component of the directory's name, if the source knows it.
    fn dir_name(&self) -> Option<String>;

    /// Reads `attr` in the directory reached from this one by the relative
    /// path `rel`. A source that cannot leave its directory (the daemon's
    /// `sysfs` link never does) refuses; that is the default.
    ///
    /// # Errors
    ///
    /// [`InstrumentError::Unsupported`] by default.
    fn read_via(&self, _rel: &str, _attr: &str) -> Result<Vec<u8>, InstrumentError> {
        Err(InstrumentError::Unsupported(
            "this directory cannot be left",
        ))
    }
}

#[derive(Clone)]
enum Backend {
    Path(PathBuf),
    Source(Rc<dyn AttrSource>),
}

/// One device directory under `/sys` (or a test directory shaped like one),
/// or the same directory seen through an [`AttrSource`].
#[derive(Clone)]
pub struct SysfsDir {
    backend: Backend,
}

impl std::fmt::Debug for SysfsDir {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.backend {
            Backend::Path(p) => f.debug_tuple("SysfsDir").field(p).finish(),
            // Never the source's own text: a directory name can be a serial.
            Backend::Source(_) => f.write_str("SysfsDir(source)"),
        }
    }
}

impl PartialEq for SysfsDir {
    fn eq(&self, other: &Self) -> bool {
        match (&self.backend, &other.backend) {
            (Backend::Path(a), Backend::Path(b)) => a == b,
            (Backend::Source(a), Backend::Source(b)) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl Eq for SysfsDir {}

impl SysfsDir {
    /// Wraps a directory. Nothing is read yet.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            backend: Backend::Path(dir.into()),
        }
    }

    /// A directory read through `source` (a driver program's `sysfs` link).
    pub fn from_source(source: Rc<dyn AttrSource>) -> Self {
        Self {
            backend: Backend::Source(source),
        }
    }

    /// The directory's path; empty for a directory read through a source,
    /// which has no path of its own (see [`SysfsDir::dir_name`]).
    pub fn path(&self) -> &Path {
        match &self.backend {
            Backend::Path(p) => p,
            Backend::Source(_) => Path::new(""),
        }
    }

    /// The last component of the directory's name, if there is one.
    pub fn dir_name(&self) -> Option<String> {
        match &self.backend {
            Backend::Path(p) => p.file_name().and_then(|n| n.to_str()).map(str::to_owned),
            Backend::Source(s) => s.dir_name(),
        }
    }

    /// Whether an attribute file exists.
    pub fn has(&self, attr: &str) -> bool {
        match &self.backend {
            Backend::Path(dir) => dir.join(attr).is_file(),
            Backend::Source(s) => s.has(attr),
        }
    }

    /// Reads attribute `attr` of the directory reached by the relative path
    /// `rel` (the POWER-Z reader's USB serial is at `device/../serial`).
    ///
    /// # Errors
    ///
    /// As [`SysfsDir::read_bytes`]; a source that cannot leave its directory
    /// answers [`InstrumentError::Unsupported`].
    pub fn read_via(&self, rel: &str, attr: &str) -> Result<Vec<u8>, InstrumentError> {
        match &self.backend {
            Backend::Path(dir) => SysfsDir::new(dir.join(rel)).read_bytes(attr),
            Backend::Source(s) => s.read_via(rel, attr),
        }
    }

    /// Reads an attribute as raw bytes, at most [`ATTR_MAX_BYTES`]. A missing
    /// file or directory is [`InstrumentError::Absent`]; a read error (the
    /// kernel returns one when the device stops answering) is
    /// [`InstrumentError::Io`]. Error text names `attr` only, never the
    /// directory. `attr` must be a plain file name.
    pub fn read_bytes(&self, attr: &str) -> Result<Vec<u8>, InstrumentError> {
        if attr.is_empty() || attr.contains(['/', '\\']) || attr == "." || attr == ".." {
            return Err(InstrumentError::Unsupported(
                "attribute name is not a plain file name",
            ));
        }
        let dir = match &self.backend {
            Backend::Path(dir) => dir,
            Backend::Source(s) => return s.read_bytes(attr),
        };
        let path = dir.join(attr);
        // Error text names the attribute only, never the full path: a sysfs
        // path can contain a device serial (a 1-Wire id). The caller knows
        // which directory it asked.
        // Only a regular file is read. Opening a FIFO would block forever
        // and opening a device node can have effects; real attributes are
        // regular files (#323).
        let kind = fs::metadata(&path).map_err(|e| map_io(attr, &e))?;
        if !kind.is_file() {
            return Err(InstrumentError::Io(format!("{attr}: not a regular file")));
        }
        let file = fs::File::open(&path).map_err(|e| map_io(attr, &e))?;
        let mut bytes = Vec::new();
        file.take(ATTR_MAX_BYTES)
            .read_to_end(&mut bytes)
            .map_err(|e| map_io(attr, &e))?;
        Ok(bytes)
    }

    /// Reads an attribute as text with surrounding whitespace removed.
    /// Invalid UTF-8 is [`InstrumentError::Malformed`].
    pub fn read_trimmed(&self, attr: &str) -> Result<String, InstrumentError> {
        let bytes = self.read_bytes(attr)?;
        match String::from_utf8(bytes) {
            Ok(text) => Ok(text.trim().to_owned()),
            Err(e) => Err(InstrumentError::Malformed(
                sawbones_reading::WorldText::from_bytes_lossy(
                    e.as_bytes(),
                    crate::RAW_TEXT_MAX_BYTES,
                ),
            )),
        }
    }

    /// Reads an attribute as a signed integer, which is how hwmon and IIO
    /// report raw values (millivolts, milliamps, millidegrees).
    pub fn read_i64(&self, attr: &str) -> Result<i64, InstrumentError> {
        let text = self.read_trimmed(attr)?;
        text.parse().map_err(|_| {
            InstrumentError::Malformed(sawbones_reading::WorldText::new(
                &text,
                crate::RAW_TEXT_MAX_BYTES,
            ))
        })
    }
}

/// Reads all of `reader`, which must hold at most [`ATTR_MAX_BYTES`]. One
/// byte more is an error rather than a cut-off value: a number cut short
/// would still parse as a number. The daemon's `sysfs` link reads with this.
///
/// # Errors
///
/// The read's own error, or [`io::ErrorKind::InvalidData`] when the data is
/// longer than [`ATTR_MAX_BYTES`].
pub fn read_bounded(reader: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(ATTR_MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > ATTR_MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "attribute is longer than the limit",
        ));
    }
    Ok(bytes)
}

fn map_io(attr: &str, e: &io::Error) -> InstrumentError {
    if e.kind() == io::ErrorKind::NotFound {
        InstrumentError::Absent(attr.to_owned())
    } else {
        InstrumentError::Io(format!("{attr}: {}", e.kind()))
    }
}

/// Finds every directory directly under `class_dir` whose `name` attribute
/// equals `name`, sorted by path. For hwmon, `class_dir` is
/// `/sys/class/hwmon` and `name` is the driver's name (`powerz`, `sht4x`).
/// A missing `class_dir` gives an empty list.
pub fn find_by_name(class_dir: &Path, name: &str) -> Vec<SysfsDir> {
    let Ok(entries) = fs::read_dir(class_dir) else {
        return Vec::new();
    };
    let mut found: Vec<SysfsDir> = entries
        .filter_map(Result::ok)
        .map(|e| SysfsDir::new(e.path()))
        .filter(|d| d.read_trimmed("name").is_ok_and(|n| n == name))
        .collect();
    found.sort_by(|a, b| a.path().cmp(b.path()));
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sawbones-sysfs-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct Fixed(Vec<(&'static str, &'static [u8])>);

    impl AttrSource for Fixed {
        fn read_bytes(&self, attr: &str) -> Result<Vec<u8>, InstrumentError> {
            self.0
                .iter()
                .find(|(n, _)| *n == attr)
                .map(|(_, b)| b.to_vec())
                .ok_or_else(|| InstrumentError::Absent(attr.to_owned()))
        }

        fn has(&self, attr: &str) -> bool {
            self.0.iter().any(|(n, _)| *n == attr)
        }

        fn dir_name(&self) -> Option<String> {
            Some("28-0000".to_owned())
        }
    }

    #[test]
    fn a_directory_read_through_a_source_reads_the_same_way() {
        let dir = SysfsDir::from_source(Rc::new(Fixed(vec![
            ("name", b"powerz\n"),
            ("in0_input", b"5012\n"),
        ])));
        assert!(dir.has("name"));
        assert!(!dir.has("curr1_input"));
        assert_eq!(dir.read_trimmed("name").unwrap(), "powerz");
        assert_eq!(dir.read_i64("in0_input").unwrap(), 5012);
        assert!(matches!(
            dir.read_bytes("curr1_input"),
            Err(InstrumentError::Absent(_))
        ));
        // A name with a separator never reaches the source.
        assert!(matches!(
            dir.read_bytes("../name"),
            Err(InstrumentError::Unsupported(_))
        ));
        assert_eq!(dir.dir_name().as_deref(), Some("28-0000"));
        assert!(matches!(
            dir.read_via("device/..", "serial"),
            Err(InstrumentError::Unsupported(_))
        ));
        assert_eq!(dir, dir.clone());
        assert_ne!(dir, SysfsDir::new("/x"));
    }

    #[test]
    fn a_bounded_read_refuses_one_byte_too_many() {
        let at_limit = vec![b'7'; ATTR_MAX_BYTES as usize];
        assert_eq!(read_bounded(&at_limit[..]).unwrap().len(), at_limit.len());
        let over = vec![b'7'; ATTR_MAX_BYTES as usize + 1];
        assert_eq!(
            read_bounded(&over[..]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(read_bounded(&b""[..]).unwrap().is_empty());
    }

    #[test]
    fn reads_trimmed_text_and_integers() {
        let root = scratch("read");
        fs::write(root.join("name"), "powerz\n").unwrap();
        fs::write(root.join("in0_input"), "5012\n").unwrap();
        fs::write(root.join("curr1_input"), "-250\n").unwrap();
        let dir = SysfsDir::new(&root);
        assert!(dir.has("name"));
        assert_eq!(dir.read_trimmed("name").unwrap(), "powerz");
        assert_eq!(dir.read_i64("in0_input").unwrap(), 5012);
        assert_eq!(dir.read_i64("curr1_input").unwrap(), -250);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_missing_attribute_is_absent_and_junk_is_malformed() {
        let root = scratch("missing");
        fs::write(root.join("in0_input"), "five volts\n").unwrap();
        let dir = SysfsDir::new(&root);
        assert!(matches!(
            dir.read_i64("in9_input"),
            Err(InstrumentError::Absent(_))
        ));
        assert!(matches!(
            dir.read_i64("in0_input"),
            Err(InstrumentError::Malformed(_))
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn regression_323_only_a_regular_file_is_read() {
        let root = scratch("kinds");
        fs::create_dir_all(root.join("a_directory")).unwrap();
        let dir = SysfsDir::new(&root);
        assert!(matches!(
            dir.read_bytes("a_directory"),
            Err(InstrumentError::Io(_))
        ));
        // A FIFO with no writer would block an open forever. It must be
        // refused without being opened.
        let made = std::process::Command::new("mkfifo")
            .arg(root.join("a_fifo"))
            .status()
            .is_ok_and(|s| s.success());
        if made {
            assert!(matches!(
                dir.read_bytes("a_fifo"),
                Err(InstrumentError::Io(_))
            ));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_attribute_name_cannot_walk_out_of_the_directory() {
        let dir = SysfsDir::new(scratch("walk"));
        for bad in ["../secret", "a/b", "..", "", "a\\b"] {
            assert!(
                matches!(dir.read_bytes(bad), Err(InstrumentError::Unsupported(_))),
                "{bad}"
            );
        }
        fs::remove_dir_all(dir.path()).unwrap();
    }

    #[test]
    fn finds_devices_by_driver_name_in_path_order() {
        let class = scratch("class");
        for (n, name) in [
            ("hwmon0", "cpu_thermal"),
            ("hwmon2", "powerz"),
            ("hwmon1", "powerz"),
        ] {
            fs::create_dir_all(class.join(n)).unwrap();
            fs::write(class.join(n).join("name"), format!("{name}\n")).unwrap();
        }
        let found = find_by_name(&class, "powerz");
        let names: Vec<_> = found
            .iter()
            .map(|d| d.path().file_name().unwrap().to_owned())
            .collect();
        assert_eq!(names, ["hwmon1", "hwmon2"]);
        assert!(find_by_name(&class.join("nope"), "powerz").is_empty());
        fs::remove_dir_all(class).unwrap();
    }

    #[test]
    fn errors_name_the_attribute_and_never_the_directory() {
        // A directory named like a 1-Wire device (synthetic id).
        let root = scratch("28-00000000feed");
        fs::create_dir_all(root.join("a_directory")).unwrap();
        let dir = SysfsDir::new(&root);
        let missing = dir.read_bytes("temperature").unwrap_err();
        assert_eq!(missing, InstrumentError::Absent("temperature".to_owned()));
        let not_file = dir.read_bytes("a_directory").unwrap_err();
        assert_eq!(
            not_file,
            InstrumentError::Io("a_directory: not a regular file".to_owned())
        );
        let gone = SysfsDir::new(root.join("vanished")).read_bytes("w1_slave");
        assert_eq!(gone, Err(InstrumentError::Absent("w1_slave".to_owned())));
        for e in [missing, not_file, gone.unwrap_err()] {
            assert!(!e.to_string().contains("feed"), "{e}");
            assert!(!e.to_string().contains('/'), "{e}");
        }
        fs::remove_dir_all(root).unwrap();
    }
}
