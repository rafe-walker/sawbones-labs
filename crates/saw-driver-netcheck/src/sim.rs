//! Sim mode: a synthetic wired interface. Every value is synthetic.

use std::collections::BTreeMap;

use sawbones_instrument::sysfs::AttrSource;
use sawbones_instrument::InstrumentError;

/// Synthetic `ethtool -S` output.
pub const SIM_ETHTOOL_STATS: &str = "NIC statistics:\n     rx_packets: 1000\n     tx_packets: 900\n     rx_bytes: 123456\n     tx_bytes: 654321\n     rx_crc_errors: 0\n";

/// The interface's directory: four files.
#[derive(Debug, Clone)]
pub struct SimInterface(BTreeMap<&'static str, &'static str>);

impl Default for SimInterface {
    fn default() -> Self {
        Self(BTreeMap::from([
            ("operstate", "up\n"),
            ("carrier", "1\n"),
            ("speed", "1000\n"),
            ("duplex", "full\n"),
        ]))
    }
}

impl AttrSource for SimInterface {
    fn read_bytes(&self, attr: &str) -> Result<Vec<u8>, InstrumentError> {
        self.0
            .get(attr)
            .map(|t| t.as_bytes().to_vec())
            .ok_or_else(|| InstrumentError::Absent(attr.to_owned()))
    }

    fn has(&self, attr: &str) -> bool {
        self.0.contains_key(attr)
    }

    fn dir_name(&self) -> Option<String> {
        None
    }
}
