//! The host's listen-only serial taps.
//!
//! A tap hears someone else's serial line (the inverter's RS232, the
//! battery's RS485) and records it to a file in the state directory. It
//! never transmits, and **what it heard never leaves that file**.
//!
//! ## What the agent can learn from a tap
//!
//! Only numbers about the capture, as readings of quantity `count` with no
//! unit (channel names are fixed, chosen here, and none comes from the line):
//!
//! | Channel | Meaning |
//! | --- | --- |
//! | `bytes` | bytes written to the capture |
//! | `chunks` | reads that heard something |
//! | `frames_crc_ok` | frames whose CRC-16 checked, by Modbus RTU or JBD shape |
//! | `quiet_reads` | reads in a row that heard nothing, up to now |
//! | `unframed_runs` | stretches of bytes that matched no CRC-valid frame (a frame with a bad checksum is one) |
//! | `capturing` | flag: 1 while the tap is reading the line, 0 once it has stopped (cap or fault) |
//! | `file_bytes` | the capture file's size |
//! | `last_byte_unix_s` | whole seconds since the Unix epoch at the last read that heard a byte; absent until one |
//!
//! A tap that has stopped at its byte, time or read cap stops answering: its
//! last readings keep their old times, its final answer says `capturing` 0
//! and leaves out `quiet_reads` (no reads happen any more), and the host
//! reports a host-written [`CaptureState`] in `inventory` and `orient`.
//!
//! `unframed_runs` is not a count of bad checksums: a run of line noise is
//! one too, and a run is counted once the next good frame ends it. The tap
//! cannot tell a corrupted frame from noise.
//!
//! ## How bytes are kept in
//!
//! - The captured bytes go through a [`sawbones_capture::CaptureWriter`] into a
//!   counting writer over the capture file, and nowhere else. As a driver
//!   program ([`driver::DriverTap`], #534 step 6) the daemon reads the port
//!   itself ([`driver::CapturingLink`]), writes the capture with its own
//!   bounded writer and forwards the same bytes to the driver, which only
//!   counts frames; the byte, time and read caps and the capture state are the
//!   daemon's. In process (`in_process::HostTap`, only with the
//!   `in-process-taps` feature: the simulated world and the tests) a
//!   `sawbones_serial_tap::Tap` does the same over a frame scanner on the link.
//! - Both implement `Instrument` and nothing more: their observations
//!   are built from integers; their identity is `None` (no model, serial or
//!   firmware text); the errors they return carry fixed text only (an error
//!   kind, never bytes).
//! - The capture directory is `captures/` in the state directory, mode 0700,
//!   and each file is created new, mode 0600. A path inside a git work tree
//!   is refused, as the tap crate's privacy rules ask.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sawbones_capture::LineSettings;
use sawbones_instrument::InstrumentError;
use sawbones_reading::Ident;

pub mod driver;
#[cfg(feature = "in-process-taps")]
pub mod in_process;

#[cfg(feature = "in-process-taps")]
pub use in_process::{CountingWriter, HostTap, TeeLink};

/// The capture directory's name under the state directory.
pub const CAPTURE_DIR: &str = "captures";

/// The most capture files one tap makes in one run of the host. A fault or a
/// hang-up drops the reader and opens a fresh one, which starts a new file;
/// past this the tap stays withheld until the host restarts, so a flapping
/// adapter cannot fill the disk.
pub const MAX_CAPTURE_FILES: u32 = 64;

/// The most bytes the captures directory may already hold before any tap is
/// allowed to start a new capture file, counted at every open so the bound
/// holds across restarts (#351). Past it a tap is refused and says so; sawd
/// never deletes a capture, the owner decides retention.
pub const MAX_CAPTURE_DIR_BYTES: u64 = 512 * 1024 * 1024;

/// The most files the captures directory may already hold (same rule).
pub const MAX_CAPTURE_DIR_FILES: u32 = 1024;

/// The most reads one poll makes while the line keeps delivering. A poll
/// catches up with what the adapter buffered since the last one and stops at
/// the first read that hears nothing.
pub const MAX_READS_PER_POLL: u32 = 32;

/// The stated bound on how far a chunk's time may lag its bytes, in
/// nanoseconds: a default of the host (USB serial adapters batch bytes),
/// not a measurement. To verify on arrival.
pub const CLOCK_UNCERTAINTY_NS: u64 = 20_000_000;

/// The longest run a tap is configured for, in seconds (one day).
pub const MAX_SECONDS_LIMIT: u64 = 86_400;
/// The default run, in seconds (the tap crate's ten minutes).
pub const DEFAULT_MAX_SECONDS: u64 = 600;
/// The most bytes a tap may be configured to capture (the capture format's
/// own cap).
pub const MAX_BYTES_LIMIT: u64 = 64 * 1024 * 1024;
/// The default byte cap (the tap crate's 1 MiB).
pub const DEFAULT_MAX_BYTES: u64 = 1024 * 1024;

/// Channel names. Fixed here; nothing from a line can reach one.
mod vocab_names {
    pub const BYTES: &str = "bytes";
    pub const CHUNKS: &str = "chunks";
    pub const CAPTURING: &str = "capturing";
    pub const QUIET_READS: &str = "quiet_reads";
    pub const FILE_BYTES: &str = "file_bytes";
    pub const LAST_BYTE_UNIX_S: &str = "last_byte_unix_s";
    #[cfg(feature = "in-process-taps")]
    pub const UNFRAMED_RUNS: &str = "unframed_runs";
}

/// Where a tap is in its capture, written by the host (never from the line).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CaptureState {
    /// The port is open and nothing has been heard yet. An unplugged pair,
    /// a dead inverter and a wrong port all look like this; so does a quiet
    /// line.
    NothingHeardYet,
    /// Reading the line and writing the capture.
    Capturing,
    /// Stopped: the byte cap was reached.
    StoppedAtByteCap,
    /// Stopped: the time cap was reached.
    StoppedAtTimeCap,
    /// Stopped: the read cap was reached.
    StoppedAtReadCap,
    /// Stopped: the capture could not be written, or the reader was dropped
    /// after a fault.
    StoppedAtFault,
    /// Never opened: a check refused it, for the stated reason. Latched
    /// until the host restarts.
    Refused(RefusalReason),
}

/// Why a tap was refused, from a fixed host-written list. It is picked by
/// matching the fixed texts below, never from anything a device sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RefusalReason {
    /// The tap reached its limit on capture files.
    FileCap,
    /// The captures directory failed a check (a symlink or not a directory,
    /// loose permissions, or not owned by the service user).
    CapturesDirectory,
    /// The directory is inside a git work tree, or that check could not be
    /// completed (it then counts as inside).
    GitWorkTree,
    /// Some other check refused it.
    Other,
}

impl RefusalReason {
    /// Which reason a refusal from [`prepare_capture_dir`] or
    /// [`create_capture_file_in`] was.
    #[must_use]
    pub fn of(error: &InstrumentError) -> Self {
        let InstrumentError::Unsupported(what) = error else {
            return Self::Other;
        };
        let what: &str = what;
        if what == msg::FILE_CAP || what == msg::TOO_MANY_FILES || what == msg::DIR_FULL {
            Self::FileCap
        } else if what == msg::STATE_IN_GIT || what == msg::CAPTURES_IN_GIT {
            Self::GitWorkTree
        } else if what == msg::SYMLINK || what == msg::LOOSE || what == msg::OWNER {
            Self::CapturesDirectory
        } else {
            Self::Other
        }
    }

    /// A host-written sentence for the tools.
    #[must_use]
    pub const fn describe(self) -> &'static str {
        match self {
            Self::FileCap => "the tap had reached its limit on capture files",
            Self::CapturesDirectory => "the captures directory failed a check (a symlink or not a directory, writable by group or others, or not owned by the user sawd runs as)",
            Self::GitWorkTree => "the state or captures directory is inside a git work tree, or the check for that could not be completed",
            Self::Other => "a safety or configuration check",
        }
    }
}

/// The fixed texts of the refusals in [`prepare_capture_dir`].
mod msg {
    pub const FILE_CAP: &str =
        "this tap has made its most capture files for this run; restart sawd";
    pub const DIR_FULL: &str = "the capture directory already holds its limit of capture data; sawd never deletes a capture, so move or remove old ones and restart sawd";
    pub const TOO_MANY_FILES: &str = "too many capture files in the capture directory";
    pub const STATE_IN_GIT: &str = "the state directory is inside a git work tree (or could not be checked); captures are never written there";
    pub const CAPTURES_IN_GIT: &str =
        "the capture directory is inside a git work tree; captures are never written there";
    pub const SYMLINK: &str = "the capture directory is a symlink or not a directory";
    pub const LOOSE: &str = "the capture directory is writable by group or others";
    pub const OWNER: &str = "the capture directory is not owned by the user sawd runs as";
}

impl CaptureState {
    /// A host-written sentence for the tools.
    #[must_use]
    pub const fn describe(self) -> &'static str {
        match self {
            CaptureState::NothingHeardYet => "port open, NOTHING HEARD YET (an unplugged line, a silent device or the wrong port look the same)",
            CaptureState::Capturing => "capturing",
            CaptureState::StoppedAtByteCap => "STOPPED at its byte cap: the capture file no longer grows and the counters are final; restart sawd to capture again",
            CaptureState::StoppedAtTimeCap => "STOPPED at its time cap: the capture file no longer grows and the counters are final; restart sawd to capture again",
            CaptureState::StoppedAtReadCap => "STOPPED at its read cap: the capture file no longer grows and the counters are final; restart sawd to capture again",
            CaptureState::StoppedAtFault => "STOPPED after a fault (the capture could not be written or the reader was dropped); a fresh capture file starts if the reader reopens",
            CaptureState::Refused(why) => match why {
                RefusalReason::FileCap => "REFUSED: the tap had reached its limit on capture files, so the port was not opened; it stays refused until sawd restarts",
                RefusalReason::CapturesDirectory => "REFUSED: the captures directory failed a check (a symlink or not a directory, writable by group or others, or not owned by the user sawd runs as), so the port was not opened; it stays refused until sawd restarts",
                RefusalReason::GitWorkTree => "REFUSED: the state or captures directory is inside a git work tree, or the check for that could not be completed, so the port was not opened; it stays refused until sawd restarts",
                RefusalReason::Other => "REFUSED: a safety or configuration check stopped it from opening, so the port was not opened; it stays refused until sawd restarts",
            },
        }
    }

    /// Whether the tap is still reading (or waiting to).
    #[must_use]
    pub const fn is_live(self) -> bool {
        matches!(
            self,
            CaptureState::NothingHeardYet | CaptureState::Capturing
        )
    }
}

/// What bounds one tap and what it listens at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TapSettings {
    /// The line settings the port is opened with.
    pub line: LineSettings,
    /// Stop capturing after this much time on the host clock.
    pub max_duration: Duration,
    /// Stop capturing after this many bytes.
    pub max_bytes: u64,
}

impl CaptureState {
    const fn is_live_and_heard(self) -> bool {
        matches!(self, CaptureState::Capturing)
    }
}

/// Why a capture file could not be made. Fixed text.
fn capture_error(what: &'static str) -> InstrumentError {
    InstrumentError::Unsupported(what)
}

/// Whether `dir` or any directory above it holds a `.git` entry. Fails
/// closed: a path that cannot be resolved, or an entry that cannot be
/// looked at, counts as inside.
fn inside_git_work_tree(dir: &Path) -> bool {
    let Ok(start) = std::fs::canonicalize(dir) else {
        return true;
    };
    start
        .ancestors()
        .any(|a| a.join(".git").try_exists().unwrap_or(true))
}

/// The user id this process runs as, from the owner of `/proc/self`.
/// `None` where that cannot be read (not Linux): the owner check is then
/// skipped and the mode and symlink checks stand.
fn current_uid() -> Option<u32> {
    std::fs::metadata("/proc/self").ok().map(|m| m.uid())
}

/// Every check that can refuse a capture, made **before the port is
/// opened**, and the capture directory's creation. Returns the directory.
///
/// Refuses (fixed text, [`InstrumentError::Unsupported`]): this tap having
/// made [`MAX_CAPTURE_FILES`] files already; a state directory or capture
/// directory inside a git work tree (any error looking counts as inside);
/// a `captures` entry that is a symlink or not a directory, is not owned
/// by the user this process runs as, or is writable by group or others.
///
/// # Errors
///
/// As above, and [`InstrumentError::Io`] for a file system error.
pub fn prepare_capture_dir(state_dir: &Path, made_so_far: u32) -> Result<PathBuf, InstrumentError> {
    if made_so_far >= MAX_CAPTURE_FILES {
        return Err(capture_error(msg::FILE_CAP));
    }
    if inside_git_work_tree(state_dir) {
        return Err(capture_error(msg::STATE_IN_GIT));
    }
    let state = std::fs::canonicalize(state_dir)
        .map_err(|_| InstrumentError::Io("state directory".to_owned()))?;
    let dir = state.join(CAPTURE_DIR);
    match std::fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new()
                .mode(0o700)
                .create(&dir)
                .map_err(|_| InstrumentError::Io("capture directory".to_owned()))?;
        }
        Err(_) => return Err(InstrumentError::Io("capture directory".to_owned())),
        Ok(_) => {}
    }
    let md = std::fs::symlink_metadata(&dir)
        .map_err(|_| InstrumentError::Io("capture directory".to_owned()))?;
    if md.file_type().is_symlink() || !md.is_dir() {
        return Err(capture_error(msg::SYMLINK));
    }
    if md.permissions().mode() & 0o022 != 0 {
        return Err(capture_error(msg::LOOSE));
    }
    if current_uid().is_some_and(|uid| uid != md.uid()) {
        return Err(capture_error(msg::OWNER));
    }
    if inside_git_work_tree(&dir) {
        return Err(capture_error(msg::CAPTURES_IN_GIT));
    }
    check_dir_not_full(&dir, MAX_CAPTURE_DIR_BYTES, MAX_CAPTURE_DIR_FILES)?;
    Ok(dir)
}

/// Refuses when `dir` already holds `max_bytes` of regular files or
/// `max_files` entries (#351). Counted afresh at each call, so the bound
/// holds across restarts. Anything that cannot be looked at counts as full.
fn check_dir_not_full(dir: &Path, max_bytes: u64, max_files: u32) -> Result<(), InstrumentError> {
    let entries =
        std::fs::read_dir(dir).map_err(|_| InstrumentError::Io("capture directory".to_owned()))?;
    let mut bytes = 0u64;
    let mut files = 0u32;
    for entry in entries {
        let entry = entry.map_err(|_| InstrumentError::Io("capture directory".to_owned()))?;
        let md = entry
            .metadata()
            .map_err(|_| InstrumentError::Io("capture directory".to_owned()))?;
        files = files.saturating_add(1);
        bytes = bytes.saturating_add(md.len());
        if files >= max_files || bytes >= max_bytes {
            return Err(capture_error(msg::DIR_FULL));
        }
    }
    Ok(())
}

/// Exposed for the regression test with small limits.
#[doc(hidden)]
pub fn check_capture_dir_not_full(
    dir: &Path,
    max_bytes: u64,
    max_files: u32,
) -> Result<(), InstrumentError> {
    check_dir_not_full(dir, max_bytes, max_files)
}

/// Makes the first `<id>-<n>.jsonl` in `dir` that does not exist yet,
/// created new with mode 0600. `dir` is from [`prepare_capture_dir`].
///
/// # Errors
///
/// [`InstrumentError::Io`] for a file system error and
/// [`InstrumentError::Unsupported`] when every name is taken.
pub fn create_capture_file_in(dir: &Path, id: &Ident) -> Result<(File, PathBuf), InstrumentError> {
    for n in 1..=u32::from(u16::MAX) {
        let path = dir.join(format!("{id}-{n}.jsonl"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => return Ok((file, path)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(InstrumentError::Io("capture file".to_owned())),
        }
    }
    Err(capture_error(msg::TOO_MANY_FILES))
}

/// [`prepare_capture_dir`] and then [`create_capture_file_in`]: for callers
/// that have no port to open in between (the simulated unit, tests).
///
/// # Errors
///
/// As the two functions.
pub fn create_capture_file(
    state_dir: &Path,
    id: &Ident,
    made_so_far: u32,
) -> Result<(File, PathBuf), InstrumentError> {
    let dir = prepare_capture_dir(state_dir, made_so_far)?;
    create_capture_file_in(&dir, id)
}
