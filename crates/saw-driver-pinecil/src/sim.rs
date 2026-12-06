//! Sim mode: a synthetic Pinecil V2 that makes one joint (a power surge with
//! a tip dip and a recovery) every ten reads, the same cycle as the daemon's
//! simulated bench (`sawbones-mvp-host`'s `sim` module), so a driver-backed
//! `sawd --sim` shows what the in-process reader did. Every byte is
//! synthetic.

use sawbones_instrument::InstrumentError;
use sawbones_pinecil::{
    GattSource, Uuid128, CHAR_BUILD, CHAR_BULK_LIVE_DATA, CHAR_DEVICE_ID, CHAR_DEVICE_SERIAL,
};

/// `(tip, setpoint, estimated watts times ten)` for each of the ten steps.
pub const CYCLE: [(u32, u32, u32); 10] = [
    (350, 350, 50),
    (350, 350, 50),
    (350, 350, 50),
    (350, 350, 50),
    (348, 350, 250),
    (330, 350, 300),
    (335, 350, 280),
    (342, 350, 200),
    (347, 350, 120),
    (350, 350, 60),
];

/// A synthetic iron: build string, serial and factory id, and a bulk payload
/// that steps through [`CYCLE`].
#[derive(Debug, Clone, Default)]
pub struct SimGatt {
    step: u64,
}

impl SimGatt {
    /// An iron at the start of its cycle.
    pub fn new() -> Self {
        Self::default()
    }

    /// The bulk payload for cycle step `n`.
    pub fn bulk(n: u64) -> Vec<u8> {
        let (tip, setpoint, watts) = CYCLE[usize::try_from(n % 10).unwrap_or(0)];
        let uptime = u32::try_from(n.saturating_mul(10)).unwrap_or(u32::MAX);
        let words = [
            tip, setpoint, 201, 250, 128, 3, 62, uptime, uptime, 400, 10_000, 5, 1, watts,
        ];
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }
}

impl GattSource for SimGatt {
    fn read(&mut self, characteristic: Uuid128) -> Result<Vec<u8>, InstrumentError> {
        Ok(if characteristic == CHAR_BUILD {
            b"v2.22-synthetic".to_vec()
        } else if characteristic == CHAR_DEVICE_SERIAL {
            vec![0, 0, 0, 0, 0, 0, 0, 1]
        } else if characteristic == CHAR_DEVICE_ID {
            vec![0, 0, 0, 1]
        } else if characteristic == CHAR_BULK_LIVE_DATA {
            let n = self.step;
            self.step += 1;
            Self::bulk(n)
        } else {
            return Err(InstrumentError::Unsupported("not simulated"));
        })
    }
}
