//! # sawbones-joint: PROVISIONAL
//!
//! The solder-joint detector, as a pure analysis over three channels of an
//! iron: tip temperature, setpoint and estimated power (#534, step 7). It was
//! part of `sawbones-pinecil`, which decoded the iron's telemetry and handed
//! the daemon the decoded words. The iron is a driver program now, and the
//! daemon sees only declared, checked observations, so the detector takes the
//! exact decimal text of those channels ([`JointSample::from_texts`]) and
//! reads nothing else. It reads no clock, keeps no floats and does no I/O.
//! Details of how a joint is decided are in [`JointWatch`].

#![forbid(unsafe_code)]

mod joint;

pub use joint::{
    scaled_floor, x10_text, JointOutcome, JointReport, JointSample, JointThresholds, JointWatch,
    ThresholdError, WatchError,
};
