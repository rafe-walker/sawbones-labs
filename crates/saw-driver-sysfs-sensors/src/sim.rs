//! Sim mode: synthetic attribute trees, one per family, as a recorded session
//! would replay them. The values are the daemon's simulated bench
//! (`sawbones-mvp-host`'s `sim` module), so a driver-backed `sawd --sim` shows
//! what the in-process one did. Every value is synthetic.

use std::collections::BTreeMap;
use std::rc::Rc;

use sawbones_instrument::sysfs::{AttrSource, SysfsDir};
use sawbones_instrument::InstrumentError;

use crate::Family;

/// A fixed set of attributes.
#[derive(Debug, Clone)]
pub struct MapSource {
    attrs: BTreeMap<&'static str, &'static [u8]>,
    dir_name: Option<String>,
}

impl MapSource {
    /// A source holding `attrs`.
    pub fn new(attrs: &[(&'static str, &'static [u8])], dir_name: Option<String>) -> Self {
        Self {
            attrs: attrs.iter().copied().collect(),
            dir_name,
        }
    }
}

impl AttrSource for MapSource {
    fn read_bytes(&self, attr: &str) -> Result<Vec<u8>, InstrumentError> {
        self.attrs
            .get(attr)
            .map(|b| b.to_vec())
            .ok_or_else(|| InstrumentError::Absent(attr.to_owned()))
    }

    fn has(&self, attr: &str) -> bool {
        self.attrs.contains_key(attr)
    }

    fn dir_name(&self) -> Option<String> {
        self.dir_name.clone()
    }
}

/// The 1-Wire id the simulated probe has.
pub const SIM_PROBE_DIR: &str = "28-00000000abcd";

const KM003C: &[(&str, &[u8])] = &[
    ("name", b"powerz\n"),
    ("in0_input", b"5012\n"),
    ("in0_label", b"VBUS\n"),
    ("in1_input", b"1650\n"),
    ("in1_label", b"VCC1\n"),
    ("in2_input", b"0\n"),
    ("in2_label", b"VCC2\n"),
    ("in3_input", b"612\n"),
    ("in3_label", b"VDP\n"),
    ("in4_input", b"598\n"),
    ("in4_label", b"VDM\n"),
    ("in5_input", b"3300\n"),
    ("in5_label", b"VDD\n"),
    ("curr1_input", b"250\n"),
    ("curr1_label", b"IBUS\n"),
    ("temp1_input", b"27500\n"),
    ("temp1_label", b"TEMP\n"),
];

const SHT45: &[(&str, &[u8])] = &[
    ("name", b"sht4x\n"),
    ("temp1_input", b"25100\n"),
    ("humidity1_input", b"41000\n"),
];

const DS18B20: &[(&str, &[u8])] = &[("name", b"28-00000000abcd\n"), ("temperature", b"25300\n")];

const DHT22: &[(&str, &[u8])] = &[
    ("name", b"dht11\n"),
    ("in_temp_input", b"31000\n"),
    ("in_humidityrelative_input", b"40000\n"),
];

const ACCEL: &[(&str, &[u8])] = &[
    ("name", b"kxcjk1013\n"),
    ("in_accel_scale", b"0.038326\n"),
    ("in_accel_x_raw", b"0\n"),
    ("in_accel_y_raw", b"0\n"),
    ("in_accel_z_raw", b"256\n"),
];

/// The synthetic tree for `family`. `dir_name` is what the daemon told the
/// driver; the probe's own name stands when it did not.
pub fn source(family: Family, dir_name: Option<&str>) -> Rc<dyn AttrSource> {
    let (attrs, default_name): (&[(&'static str, &'static [u8])], Option<&str>) = match family {
        Family::Km003c => (KM003C, None),
        Family::Sht45 => (SHT45, None),
        Family::Ds18b20 => (DS18B20, Some(SIM_PROBE_DIR)),
        Family::Dht22 => (DHT22, None),
        Family::Accel => (ACCEL, None),
    };
    Rc::new(MapSource::new(
        attrs,
        dir_name.or(default_name).map(str::to_owned),
    ))
}

/// [`source`] as a directory.
pub fn dir(family: Family, dir_name: Option<&str>) -> SysfsDir {
    SysfsDir::from_source(source(family, dir_name))
}
