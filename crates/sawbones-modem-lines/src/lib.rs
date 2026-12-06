//! Lowers a serial port's RTS and DTR lines straight after it is opened
//! (#349).
//!
//! Opening a Linux serial port raises DTR and RTS before any code of ours
//! runs, and on a two-wire RS485 adapter whose transmit enable follows RTS
//! that makes the adapter drive the bus for as long as the line stays up.
//! This crate shortens that to the instant between the open and the call
//! here. **It cannot remove that instant**, and it does not replace the
//! arrival check that tells which kind of adapter is on the bus: a
//! receive-only tap, or auto-direction. It is a second layer.
//!
//! The crate is the only place in the workspace allowed `unsafe`, and has
//! exactly one `unsafe` block: the `TIOCMBIC` ioctl, with a pointer to a
//! local `c_int` that lives for the whole call.

use std::io;
use std::os::fd::BorrowedFd;

/// What [`lower_rts_dtr`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lowered {
    /// RTS and DTR were cleared.
    Cleared,
    /// The device has no modem lines (a pseudo-terminal, a device that is not
    /// a serial port, or a platform without them): nothing to lower.
    NoModemLines,
}

/// Clears RTS and DTR on the terminal `fd`.
///
/// # Errors
///
/// Any other error of the ioctl, for example the descriptor being closed
/// (`EBADF`) or a driver refusing (`EIO`). Callers that listen on a bus
/// should refuse the port rather than go on with the lines in an unknown
/// state.
pub fn lower_rts_dtr(fd: BorrowedFd<'_>) -> io::Result<Lowered> {
    imp::lower(fd)
}

#[cfg(target_os = "linux")]
mod imp {
    use super::Lowered;
    use std::io;
    use std::os::fd::{AsRawFd, BorrowedFd};

    pub(super) fn lower(fd: BorrowedFd<'_>) -> io::Result<Lowered> {
        let bits: libc::c_int = libc::TIOCM_RTS | libc::TIOCM_DTR;
        // SAFETY: `fd` is a valid open descriptor for the whole call (it is
        // borrowed), and TIOCMBIC reads one `int` through the pointer, which
        // is to `bits`, alive and aligned until the call returns. The
        // request takes no other memory.
        let rc = unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCMBIC, &raw const bits) };
        if rc == 0 {
            return Ok(Lowered::Cleared);
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ENOTTY | libc::EINVAL | libc::EOPNOTSUPP) => Ok(Lowered::NoModemLines),
            _ => Err(err),
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::Lowered;
    use std::io;
    use std::os::fd::BorrowedFd;

    pub(super) fn lower(_fd: BorrowedFd<'_>) -> io::Result<Lowered> {
        Ok(Lowered::NoModemLines)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::fs::File;
    use std::os::fd::AsFd;

    /// A file that is not a terminal has no modem lines.
    #[test]
    fn a_descriptor_without_modem_lines_is_not_an_error() {
        let f = File::open("/dev/null").unwrap();
        assert_eq!(lower_rts_dtr(f.as_fd()).unwrap(), Lowered::NoModemLines);
    }

    /// A descriptor that is closed is an error, not silence.
    #[test]
    fn a_closed_descriptor_is_an_error() {
        let f = File::open("/dev/null").unwrap();
        let raw = std::os::fd::AsRawFd::as_raw_fd(&f);
        drop(f);
        // SAFETY (test only): the number was just closed; the borrow is used
        // for one ioctl that fails with EBADF, never to read or write data.
        let fd = unsafe { BorrowedFd::borrow_raw(raw) };
        assert!(lower_rts_dtr(fd).is_err());
    }
}
