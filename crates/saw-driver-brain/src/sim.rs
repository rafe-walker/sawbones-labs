//! Sim mode: a synthetic Raspberry Pi board as two in-memory trees, shaped
//! like `/sys` and `/proc`. Every value is synthetic.

use std::collections::BTreeMap;
use std::rc::Rc;

use sawbones_instrument::sysfs::AttrSource;
use sawbones_instrument::InstrumentError;

/// An in-memory tree: a relative path to the bytes of one file.
#[derive(Debug, Clone, Default)]
pub struct MemTree(BTreeMap<String, Vec<u8>>);

impl MemTree {
    /// An empty tree.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a file.
    #[must_use]
    pub fn with(mut self, path: &str, text: &str) -> Self {
        self.0.insert(path.to_owned(), text.as_bytes().to_vec());
        self
    }
}

impl AttrSource for MemTree {
    fn read_bytes(&self, attr: &str) -> Result<Vec<u8>, InstrumentError> {
        self.0
            .get(attr)
            .cloned()
            .ok_or_else(|| InstrumentError::Absent(attr.to_owned()))
    }

    fn has(&self, attr: &str) -> bool {
        self.0.contains_key(attr)
    }

    fn dir_name(&self) -> Option<String> {
        None
    }
}

/// The synthetic `/sys`: a thermal zone, a fan controller, the firmware's
/// voltage monitor and an RTC.
pub fn sys() -> Rc<dyn AttrSource> {
    Rc::new(
        MemTree::new()
            .with("class/thermal/thermal_zone0/temp", "48312\n")
            .with("class/hwmon/hwmon0/name", "cpu_thermal\n")
            .with("class/hwmon/hwmon1/name", "emc2305\n")
            .with("class/hwmon/hwmon1/fan1_input", "3120\n")
            .with("class/hwmon/hwmon1/pwm1", "128\n")
            .with("class/hwmon/hwmon1/fan1_fault", "0\n")
            .with("class/hwmon/hwmon2/name", "rpi_volt\n")
            .with("class/hwmon/hwmon2/in0_lcrit_alarm", "0\n")
            .with("class/rtc/rtc0/name", "rtc-pcf85063 1-0051\n"),
    )
}

/// The synthetic `/proc`: a kernel release and a board model.
pub fn proc() -> Rc<dyn AttrSource> {
    Rc::new(
        MemTree::new()
            .with("sys/kernel/osrelease", "6.12.0-synthetic\n")
            .with("device-tree/model", "Synthetic Compute Module 4\n"),
    )
}
