//! The soldering-joint watch as a generic analysis over declared channels
//! (#534, step 7).
//!
//! The iron's reader used to hand the host its decoded telemetry; the host
//! built a joint sample from the words. The iron is a driver program now, and
//! the host sees only observations the daemon has checked against the admitted
//! manifest. So the watch reads three channels by name, from the polled
//! observations of an iron, and nothing else: the tip temperature, the setpoint
//! and the estimated heater power. Each is accepted only with the quantity and
//! unit the analysis needs (a temperature in degrees Celsius, power in watts),
//! so a driver that declared the name for something else feeds the watch
//! nothing. The detector itself is `sawbones-joint`, a pure function of those
//! three numbers and the host's receive time.

use sawbones_instrument::vocab::{quantity, unit};
use sawbones_joint::JointSample;
use sawbones_reading::{Ident, Observation, UtcNanos};

/// The channel (`<id>/tip`) with the tip temperature, in degrees Celsius.
pub const TIP_CHANNEL: &str = "tip";
/// The channel with the setpoint, in degrees Celsius.
pub const SETPOINT_CHANNEL: &str = "setpoint";
/// The channel with the estimated heater power, in watts.
pub const POWER_CHANNEL: &str = "heater";

/// The text of the observation on channel `channel` of instrument `id`, if
/// there is one with this quantity and unit.
fn text<'a>(
    id: &Ident,
    observations: &'a [Observation],
    channel: &str,
    want_quantity: &str,
    want_unit: &str,
) -> Option<&'a str> {
    let source = format!("{id}/{channel}");
    observations
        .iter()
        .find(|o| o.source_id.as_str() == source)
        .filter(|o| {
            o.quantity.as_str() == want_quantity
                && o.unit.as_ref().is_some_and(|u| u.as_str() == want_unit)
        })
        .map(|o| o.value.text())
}

/// The names of the three channels the watch reads, as the iron's driver
/// declares them in its `joint` capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JointChannels<'a> {
    /// The tip temperature channel.
    pub tip: &'a str,
    /// The setpoint channel.
    pub setpoint: &'a str,
    /// The heater power channel.
    pub heater: &'a str,
}

/// What a poll's observations gave the watch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sampled {
    /// A channel is missing (or not in the unit the analysis needs): a partial
    /// poll, nothing to feed.
    Incomplete,
    /// A channel's value is not a plain non-negative decimal number: counted
    /// as a refused sample.
    Refused,
    /// The sample for the detector.
    Sample(JointSample),
}

/// The joint sample the observations of one poll of iron `id` give, taken at
/// `at` (the host's receive time).
#[must_use]
pub fn sample(at: UtcNanos, id: &Ident, observations: &[Observation]) -> Sampled {
    sample_on(
        at,
        id,
        observations,
        &JointChannels {
            tip: TIP_CHANNEL,
            setpoint: SETPOINT_CHANNEL,
            heater: POWER_CHANNEL,
        },
    )
}

/// [`sample`] over the channel names a driver declared.
#[must_use]
pub fn sample_on(
    at: UtcNanos,
    id: &Ident,
    observations: &[Observation],
    channels: &JointChannels<'_>,
) -> Sampled {
    let (Some(tip), Some(set), Some(power)) = (
        text(
            id,
            observations,
            channels.tip,
            quantity::TEMP,
            unit::CELSIUS,
        ),
        text(
            id,
            observations,
            channels.setpoint,
            quantity::TEMP,
            unit::CELSIUS,
        ),
        text(
            id,
            observations,
            channels.heater,
            quantity::POWER,
            unit::WATT,
        ),
    ) else {
        return Sampled::Incomplete;
    };
    match JointSample::from_texts(at, tip, set, power) {
        Some(s) => Sampled::Sample(s),
        None => Sampled::Refused,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sawbones_instrument::vocab;
    use sawbones_reading::{
        DecimalValue, Provenance, TimestampQuality, Transport, UnitBasis, WorldText,
    };

    fn obs(id: &Ident, channel: &str, q: &str, u: Option<&str>, value: &str) -> Observation {
        Observation {
            source_id: vocab::source_id(id, channel).unwrap(),
            quantity: Ident::new(q).unwrap(),
            value: DecimalValue::parse(value).unwrap(),
            unit: u.map(|u| vocab::unit_of(u).unwrap()),
            unit_basis: UnitBasis::InferredFromName,
            received_at: UtcNanos::from_unix_nanos(0),
            source_timestamp: None,
            timestamp_quality: TimestampQuality::HostReceive { uncertainty_ns: 1 },
            provenance: Provenance {
                transport: Transport::Ble,
                broker: "iron".to_owned(),
                topic: WorldText::new("t", 8),
                raw_payload: WorldText::new("", 8),
                retained: false,
            },
        }
    }

    fn poll(id: &Ident, tip: &str, set: &str, watts: &str) -> Vec<Observation> {
        vec![
            obs(id, "tip", quantity::TEMP, Some(unit::CELSIUS), tip),
            obs(id, "setpoint", quantity::TEMP, Some(unit::CELSIUS), set),
            obs(id, "handle", quantity::TEMP, Some(unit::CELSIUS), "25.0"),
            obs(id, "heater", quantity::POWER, Some(unit::WATT), watts),
        ]
    }

    #[test]
    fn the_three_channels_make_the_sample() {
        let id = Ident::new("iron").unwrap();
        let at = UtcNanos::from_unix_nanos(5);
        assert_eq!(
            sample(at, &id, &poll(&id, "321", "350", "7.7")),
            Sampled::Sample(JointSample {
                at,
                tip_c: 321,
                setpoint_c: 350,
                watts_x10: 77
            })
        );
    }

    #[test]
    fn a_missing_or_mislabelled_channel_feeds_nothing_and_a_bad_number_is_refused() {
        let id = Ident::new("iron").unwrap();
        let other = Ident::new("iron2").unwrap();
        let at = UtcNanos::from_unix_nanos(5);
        let mut missing = poll(&id, "321", "350", "7.7");
        missing.remove(0);
        assert_eq!(sample(at, &id, &missing), Sampled::Incomplete);
        // Another instrument's channels are not this iron's.
        assert_eq!(
            sample(at, &id, &poll(&other, "321", "350", "7.7")),
            Sampled::Incomplete
        );
        // The name is not enough: the unit has to be the analysis's.
        let mut wrong = poll(&id, "321", "350", "7.7");
        wrong[3] = obs(&id, "heater", quantity::POWER, None, "7.7");
        assert_eq!(sample(at, &id, &wrong), Sampled::Incomplete);
        let mut wrong = poll(&id, "321", "350", "7.7");
        wrong[0] = obs(&id, "tip", quantity::LEVEL, Some(unit::CELSIUS), "321");
        assert_eq!(sample(at, &id, &wrong), Sampled::Incomplete);
        for bad in ["-1", "1e2"] {
            assert_eq!(
                sample(at, &id, &poll(&id, bad, "350", "7.7")),
                Sampled::Refused,
                "{bad}"
            );
        }
    }
}
