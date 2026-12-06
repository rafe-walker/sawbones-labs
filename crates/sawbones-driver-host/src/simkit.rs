//! Shared by the sim driver binary and the tests: the sim driver's manifest.
//! The sim driver (`saw-driver-sim`) serves a fake meter and has
//! misbehaving modes (crash, hang, flood, oversized frame, wrong manifest,
//! unsolicited write, bad observation, no stage 2) for tests.

/// The sim driver's name.
pub const SIM_NAME: &str = "sawbones.sim";
/// The sim driver's version.
pub const SIM_VERSION: &str = "0.1.0";

/// The sim driver's manifest, exactly as admitted in tests.
pub const SIM_MANIFEST: &str = include_str!("simkit_manifest.json");

/// The sim manifest as version `version`: what a newer or older build of the
/// sim driver describes and the owner's configuration admits.
pub fn manifest_version(version: &str) -> String {
    SIM_MANIFEST.replace(
        r#""version": "0.1.0""#,
        &format!(r#""version": "{version}""#),
    )
}

/// [`manifest_version`] with one more write frame (a harmless query), as a
/// version that asks for more than the one before it.
pub fn manifest_widened(version: &str) -> String {
    manifest_version(version).replace(
        r#""writes": ["#,
        r#""writes": [
    {"name": "opc", "template": "*OPC?", "slots": [], "effect": "instrument_only", "setting": null},"#,
    )
}

/// The same manifest with the stimulus frame listed as `instrument_only`, as
/// a careless or hostile author would write it. The safety table must refuse
/// the frame anyway (#534).
pub fn lenient_manifest() -> String {
    SIM_MANIFEST.replace(
        r#""effect": "applies_stimulus", "setting": "function"}"#,
        r#""effect": "instrument_only", "setting": "function"}"#,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sim_manifest_is_valid() {
        let m = sawbones_driver_protocol::Manifest::parse(SIM_MANIFEST.as_bytes()).unwrap();
        assert_eq!(m.driver.name, SIM_NAME);
        assert_eq!(m.driver.version, SIM_VERSION);
    }

    #[test]
    fn the_versioned_and_widened_manifests_are_valid() {
        let m = sawbones_driver_protocol::Manifest::parse(manifest_version("0.2.0").as_bytes())
            .unwrap();
        assert_eq!(m.driver.version, "0.2.0");
        let w = sawbones_driver_protocol::Manifest::parse(manifest_widened("0.3.0").as_bytes())
            .unwrap();
        assert_eq!(w.driver.version, "0.3.0");
        assert!(w.write("opc").is_some());
    }

    #[test]
    fn the_lenient_manifest_lists_the_stimulus_frame_as_instrument_only() {
        let lenient = lenient_manifest();
        assert_ne!(lenient, SIM_MANIFEST);
        let m = sawbones_driver_protocol::Manifest::parse(lenient.as_bytes()).unwrap();
        assert_eq!(
            m.write("conf").unwrap().effect,
            sawbones_instrument::ConfigEffect::InstrumentOnly
        );
    }
}
