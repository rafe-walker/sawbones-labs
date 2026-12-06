//! A validated kernel network interface name.

use std::fmt;

use thiserror::Error;

/// Why an interface name was refused. The text is never part of the error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum InterfaceError {
    /// The name was empty.
    #[error("interface name is empty")]
    Empty,
    /// The name was longer than 15 bytes (the kernel limit).
    #[error("interface name is longer than 15 bytes")]
    TooLong,
    /// The name held a character outside `A-Z a-z 0-9 _ . -`.
    #[error("interface name has a character outside A-Z a-z 0-9 _ . -")]
    BadCharacter,
    /// The name was `.` or `..`, or began with `-` (which an argument parser
    /// would read as a flag).
    #[error("interface name is not allowed: dot name or leading dash")]
    Reserved,
}

/// A kernel network interface name.
///
/// Rules: 1 to 15 bytes of `A-Z a-z 0-9 _ . -`, not `.` or `..`, and not
/// starting with `-`. The kernel itself allows a leading dash; this type does
/// not, so a name can never look like a flag
/// (see `dev_valid_name` in the kernel's `net/core/dev.c`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Interface(String);

impl Interface {
    /// Longest name, in bytes (the kernel's `IFNAMSIZ` minus the NUL).
    pub const MAX_BYTES: usize = 15;

    /// Validates a name.
    pub fn new(name: &str) -> Result<Self, InterfaceError> {
        if name.is_empty() {
            return Err(InterfaceError::Empty);
        }
        if name.len() > Self::MAX_BYTES {
            return Err(InterfaceError::TooLong);
        }
        if !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        {
            return Err(InterfaceError::BadCharacter);
        }
        if name == "." || name == ".." || name.starts_with('-') {
            return Err(InterfaceError::Reserved);
        }
        Ok(Self(name.to_owned()))
    }

    /// The name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Interface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_interface_names_pass() {
        for ok in [
            "eth0",
            "wlan1",
            "enp1s0",
            "end0",
            "br-lan",
            "a.b_c",
            "x",
            "123456789012345",
        ] {
            assert!(Interface::new(ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn interface_injection_attempts_are_refused() {
        let cases: &[(&str, InterfaceError)] = &[
            ("", InterfaceError::Empty),
            ("1234567890123456", InterfaceError::TooLong),
            ("eth0 ", InterfaceError::BadCharacter),
            ("eth 0", InterfaceError::BadCharacter),
            ("eth0;reboot", InterfaceError::BadCharacter),
            ("eth0|id", InterfaceError::BadCharacter),
            ("$(id)", InterfaceError::BadCharacter),
            ("`id`", InterfaceError::BadCharacter),
            ("eth0\n", InterfaceError::BadCharacter),
            ("eth0\0", InterfaceError::BadCharacter),
            ("../eth0", InterfaceError::BadCharacter),
            ("a/b", InterfaceError::BadCharacter),
            ("eth:0", InterfaceError::BadCharacter),
            ("ethé", InterfaceError::BadCharacter),
            ("--help", InterfaceError::Reserved),
            ("-S", InterfaceError::Reserved),
            ("-", InterfaceError::Reserved),
            (".", InterfaceError::Reserved),
            ("..", InterfaceError::Reserved),
        ];
        for (text, want) in cases {
            assert_eq!(Interface::new(text), Err(*want), "{text:?}");
        }
    }

    #[test]
    fn interface_length_boundary_is_fifteen_bytes() {
        assert!(Interface::new(&"a".repeat(15)).is_ok());
        assert_eq!(
            Interface::new(&"a".repeat(16)),
            Err(InterfaceError::TooLong)
        );
    }
}
