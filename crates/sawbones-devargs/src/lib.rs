//! # sawbones-devargs: PROVISIONAL
//!
//! Validated names of the devices an instrument is reached through, in the
//! one place both the daemon and the readers can use them (#534). The daemon
//! needs them to read its configuration and to build the fixed object paths
//! of a `command` link; the reader crates (`sawbones-pinecil`) re-export them.
//! Keeping them here means the daemon does not link a reader crate just to
//! check a Bluetooth address.
//!
//! - [`BluetoothAddress`] and [`AdapterName`]: both become parts of a D-Bus
//!   object path that is passed to `busctl` as one argument, so nothing but
//!   hexadecimal digits, colons and the adapter pattern gets through.
//! - [`Interface`]: a kernel network interface name, which becomes an
//!   argument of `ethtool` and a directory under `/sys/class/net`.

#![forbid(unsafe_code)]

mod address;
mod interface;

pub use address::{AdapterName, AddressError, BluetoothAddress};
pub use interface::{Interface, InterfaceError};
