//! The channel names a passive network check may serve, and the wrapper that
//! enforces them. Used by the network-check driver, so a name `ethtool -S`
//! prints is never a channel, a source id or an outbox key.

use sawbones_instrument::vocab;
use sawbones_instrument::{Identity, Instrument, InstrumentError, InstrumentKind};
use sawbones_reading::{Ident, Observation};

/// The channel names a network check may serve: the two link readings and
/// the standard kernel network counters, as compiled constants. Anything
/// else `ethtool -S` prints is the driver's own text and is dropped (and
/// counted), so no driver-chosen name becomes a channel, a source id or an
/// outbox key.
pub const NET_CHANNELS: [&str; 24] = [
    "link_speed",
    "carrier",
    "rx_packets",
    "tx_packets",
    "rx_bytes",
    "tx_bytes",
    "rx_errors",
    "tx_errors",
    "rx_dropped",
    "tx_dropped",
    "multicast",
    "collisions",
    "rx_length_errors",
    "rx_over_errors",
    "rx_crc_errors",
    "rx_frame_errors",
    "rx_fifo_errors",
    "rx_missed_errors",
    "tx_aborted_errors",
    "tx_carrier_errors",
    "tx_fifo_errors",
    "tx_heartbeat_errors",
    "tx_window_errors",
    "rx_long_length_errors",
];

/// The channel that counts what was dropped.
pub const NET_DROPPED_CHANNEL: &str = "counters_dropped";

/// A network check that serves only host-minted channel names.
pub struct MintedNames<I: Instrument> {
    inner: I,
    dropped: u64,
}

impl<I: Instrument> MintedNames<I> {
    /// `inner`, serving only the minted names.
    pub fn new(inner: I) -> Self {
        Self { inner, dropped: 0 }
    }

    /// How many observations were dropped for a name off the list.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

impl<I: Instrument> Instrument for MintedNames<I> {
    fn id(&self) -> &Ident {
        self.inner.id()
    }

    fn kind(&self) -> InstrumentKind {
        self.inner.kind()
    }

    fn identify(&mut self) -> Result<Identity, InstrumentError> {
        self.inner.identify()
    }

    fn poll(&mut self) -> Result<Vec<Observation>, InstrumentError> {
        let all = self.inner.poll()?;
        let template = all.first().cloned();
        let prefix = format!("{}/", self.inner.id());
        let mut kept = Vec::new();
        for mut o in all {
            let minted = o
                .source_id
                .as_str()
                .strip_prefix(&prefix)
                .and_then(|name| NET_CHANNELS.iter().find(|k| **k == name));
            match minted {
                Some(name) => {
                    o.source_id = vocab::source_id(self.inner.id(), name)?;
                    kept.push(o);
                }
                None => self.dropped = self.dropped.saturating_add(1),
            }
        }
        if let Some(mut t) = template {
            t.source_id = vocab::source_id(self.inner.id(), NET_DROPPED_CHANNEL)?;
            t.quantity = sawbones_reading::Ident::new(vocab::quantity::COUNT)
                .map_err(|_| InstrumentError::InvalidId)?;
            t.value = sawbones_reading::DecimalValue::parse(&self.dropped.to_string())
                .map_err(|_| InstrumentError::Unsupported("counter is not a decimal"))?;
            t.unit = None;
            t.unit_basis = sawbones_reading::UnitBasis::Unknown;
            kept.push(t);
        }
        Ok(kept)
    }

    fn health(&self) -> sawbones_instrument::Health {
        self.inner.health()
    }
}
