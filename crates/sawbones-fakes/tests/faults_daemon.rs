//! The fault suite again, through the daemon and a front end.
//!
//! `faults.rs` runs every fault against the single-process `sawd
//! --config`. This file includes the same tests, unchanged, and the rig in
//! `common` (which recognises this test binary by its name) starts `sawd
//! daemon` on the fake bench and speaks MCP to it through `sawd front`.
//! So each fault, and each bound the suite states (a reply later than the
//! reply bound is a hang), is checked on the path the brain will run.

#![cfg(target_os = "linux")]

#[path = "faults.rs"]
mod faults;
