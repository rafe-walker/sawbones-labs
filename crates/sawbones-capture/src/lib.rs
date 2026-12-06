//! # sawbones-capture: PROVISIONAL
//!
//! The serial capture file and its bounded writer, split out of
//! `sawbones-serial-tap` so the daemon can write a listen-only tap's capture
//! without linking any decoder (#534, step 6). What is here:
//!
//! - [`capture`]: the [`Capture`] model and its file format: plain,
//!   append-only, diff-able JSON Lines with integer nanoseconds and
//!   lower-case hex, read back with strict checks and caps, and the
//!   [`CaptureWriter`] that enforces [`Limits`] as it writes.
//! - [`mod@line`]: the [`LineSettings`] a capture records and a port is opened
//!   with.
//!
//! `sawbones-serial-tap` re-exports both modules, so its paths are
//! unchanged. Nothing here reads a port, finds a frame or decodes a value.
//!
//! ## Privacy: real captures never enter the repository
//!
//! A capture of a real line is a raw site recording. It can hold serial
//! numbers and the owner's system details. It must never be committed to
//! this public repository. The library has no default output path: it writes
//! to whatever [`std::io::Write`] the host passes in, and the host writes
//! real captures outside any git work tree.

#![forbid(unsafe_code)]
#![deny(clippy::indexing_slicing)]

pub mod capture;
pub mod line;

pub use capture::{
    Capture, CaptureError, CaptureErrorKind, CaptureHeader, CaptureReader, CaptureWriter, Chunk,
    Limits, CAPTURE_SCHEMA,
};
pub use line::{LineSettings, Parity};
