//! Sim mode: a synthetic Modbus RTU conversation, replayed as a recorded
//! session would be: one frame per read, with a quiet read after each request
//! and response pair, and the first response corrupted (a wrong checksum) so
//! one unframed run is counted. The same script as the daemon's simulated
//! solar line. Every byte is synthetic.

use std::io;
use std::time::Duration;

use sawbones_instrument::ListenLink;
use sawbones_serial_tap::synthetic;

/// A listen-only link that replays the script.
#[derive(Debug, Clone, Default)]
pub struct SimSolar {
    reads: u64,
}

impl SimSolar {
    /// A link at the start of its script.
    pub fn new() -> Self {
        Self::default()
    }

    /// The good request the script repeats.
    pub fn request() -> Vec<u8> {
        synthetic::rtu_read_request(1, 3, 201, 2)
    }

    /// The good response the script repeats.
    pub fn response() -> Vec<u8> {
        synthetic::rtu_read_response(1, 3, &[0x1234, 0x0056])
    }
}

impl ListenLink for SimSolar {
    fn read(&mut self, buf: &mut [u8], _timeout: Duration) -> io::Result<usize> {
        let n = self.reads;
        self.reads += 1;
        let bytes = match (n / 3, n % 3) {
            (_, 0) => Self::request(),
            (0, 1) => {
                let mut bad = Self::response();
                if let Some(last) = bad.last_mut() {
                    *last ^= 0xFF;
                }
                bad
            }
            (_, 1) => Self::response(),
            _ => return Ok(0),
        };
        let len = bytes.len().min(buf.len());
        match (buf.get_mut(..len), bytes.get(..len)) {
            (Some(to), Some(from)) => to.copy_from_slice(from),
            _ => return Ok(0),
        }
        Ok(len)
    }
}
