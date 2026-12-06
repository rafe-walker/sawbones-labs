//! Small helpers for reading and parsing one attribute file.
//!
//! A reader parses the raw bytes first and keeps the raw text only as
//! [`WorldText`] (in provenance and in errors). Nothing here puts file
//! contents into an error message.

use sawbones_instrument::sysfs::SysfsDir;
use sawbones_instrument::{InstrumentError, RAW_TEXT_MAX_BYTES};
use sawbones_reading::WorldText;

/// The raw bytes of one attribute file.
pub(crate) struct Attr {
    pub(crate) raw: Vec<u8>,
}

impl Attr {
    /// Reads `attr` from `dir`, at most `ATTR_MAX_BYTES` bytes.
    pub(crate) fn read(dir: &SysfsDir, attr: &str) -> Result<Self, InstrumentError> {
        Ok(Self {
            raw: dir.read_bytes(attr)?,
        })
    }

    pub(crate) fn malformed(&self) -> InstrumentError {
        InstrumentError::Malformed(WorldText::from_bytes_lossy(&self.raw, RAW_TEXT_MAX_BYTES))
    }

    /// The content as UTF-8 text without surrounding whitespace.
    pub(crate) fn text(&self) -> Result<&str, InstrumentError> {
        std::str::from_utf8(&self.raw)
            .map(str::trim)
            .map_err(|_| self.malformed())
    }
}
