//! Sim mode: the vendor document's example frame, replayed, as a recorded
//! session would be. The frame is the daemon's simulated bench
//! (`sawbones-mvp-host`'s `sim` module), so a driver-backed `sawd --sim`
//! shows what the in-process radar did. Every byte is synthetic.

use std::io;
use std::time::Duration;

use sawbones_instrument::ListenLink;

/// The LD2410C vendor document's basic report example (v1.00): a stationary
/// target, moving distance 81 cm, stationary energy 59.
pub const SIM_RADAR_FRAME: [u8; 23] = [
    0xF4, 0xF3, 0xF2, 0xF1, 0x0D, 0x00, 0x02, 0xAA, 0x02, 0x51, 0x00, 0x00, 0x00, 0x00, 0x3B, 0x00,
    0x00, 0x55, 0x00, 0xF8, 0xF7, 0xF6, 0xF5,
];

/// A receive-only link that delivers one report frame per read.
#[derive(Debug, Clone, Copy, Default)]
pub struct SimRadar;

impl SimRadar {
    /// A link at the start of its script.
    pub fn new() -> Self {
        Self
    }
}

impl ListenLink for SimRadar {
    fn read(&mut self, buf: &mut [u8], _timeout: Duration) -> io::Result<usize> {
        let n = SIM_RADAR_FRAME.len().min(buf.len());
        match (buf.get_mut(..n), SIM_RADAR_FRAME.get(..n)) {
            (Some(to), Some(from)) => to.copy_from_slice(from),
            _ => return Ok(0),
        }
        Ok(n)
    }
}
