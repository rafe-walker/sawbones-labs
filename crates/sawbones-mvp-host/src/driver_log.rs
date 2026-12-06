//! The driver lifecycle record (#534): an attach, a detach, a swap, a failed
//! swap or a crash of a driver, one JSON line each, appended and synced.
//!
//! The engine's file journal has no entry kind for it (its entries are
//! intents and outcomes), so the S.A.W. keeps these in a file of their own
//! beside it, `driver-events.jrn` in the state directory (gap 12 of the
//! switch plan: the S.A.W.'s own entry kinds stay in the S.A.W.). Each line
//! is a [`crate::journal::Entry`] with a `driver` body, host-written from
//! checked fields only. It is a record, not a guard: it opens no intent and
//! binds no key, and a line that cannot be written is lost, as before.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use sawbones_reading::UtcNanos;

use crate::journal::{Body, DriverRecord, Entry};

/// The file's name in the state directory.
pub const DRIVER_LOG_FILE: &str = "driver-events.jrn";

/// The open driver log.
#[derive(Debug)]
pub struct DriverLog {
    file: File,
    seq: u64,
}

impl DriverLog {
    /// Opens (or creates, 0600) the log in `state_dir`.
    ///
    /// # Errors
    ///
    /// Any failure to open it, or a symlink where the file should be.
    pub fn open(state_dir: &Path) -> std::io::Result<Self> {
        let path = state_dir.join(DRIVER_LOG_FILE);
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(crate::store::nofollow())
            .open(&path)?;
        let seq = BufReader::new(&file).lines().count() as u64;
        Ok(DriverLog { file, seq })
    }

    /// Appends one record and syncs it.
    ///
    /// # Errors
    ///
    /// Any write failure.
    pub fn record(&mut self, record: DriverRecord, at: UtcNanos) -> std::io::Result<()> {
        let entry = Entry {
            seq: self.seq + 1,
            at,
            body: Body::Driver(record),
        };
        let mut line = serde_json::to_vec(&entry).map_err(std::io::Error::other)?;
        line.push(b'\n');
        self.file.write_all(&line)?;
        self.file.sync_data()?;
        self.seq += 1;
        Ok(())
    }
}
