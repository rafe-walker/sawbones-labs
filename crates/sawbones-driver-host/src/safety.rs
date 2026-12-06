//! The closed registry of safety tables (#534 step 9b, the owner's decision of
//! 6 December 2026).
//!
//! A driver's manifest *names* its family's write-safety table
//! ([`sawbones_driver_protocol::manifest::Manifest::safety`]); the tables
//! themselves are built into the daemon from the reviewed files under
//! `standards/`. A new table needs a daemon rebuild: register it here, one
//! line in the registry table below plus its standards file. A name that is absent or not
//! in the registry gives no table, and no table means no writes and no
//! commands at all (fail closed).

use sawbones_driver_protocol::message::LinkKind;

use crate::{CommandTable, ScpiMeterTable, WriteCheck};

/// The name of the SCPI bench meter table (`standards/driver-safety-scpi-meter.toml`).
pub const SCPI_METER: &str = "scpi_meter";
/// The name of the BlueZ GATT table (`standards/driver-safety-bluez-gatt.toml`).
pub const BLUEZ_GATT: &str = "bluez_gatt";
/// The name of the passive network table (`standards/driver-safety-passive-net.toml`).
pub const PASSIVE_NET: &str = "passive_net";

/// One registered table: the link kind it was written for, and its builder.
struct Entry {
    name: &'static str,
    link: LinkKind,
    build: fn() -> Result<Box<dyn WriteCheck>, String>,
}

fn scpi() -> Result<Box<dyn WriteCheck>, String> {
    Ok(Box::new(ScpiMeterTable::builtin()?))
}
fn bluez() -> Result<Box<dyn WriteCheck>, String> {
    Ok(Box::new(CommandTable::bluez_gatt()?))
}
fn net() -> Result<Box<dyn WriteCheck>, String> {
    Ok(Box::new(CommandTable::passive_net()?))
}

/// Every table the daemon was built with. The only place a table is named.
const REGISTRY: &[Entry] = &[
    Entry {
        name: SCPI_METER,
        link: LinkKind::Serial,
        build: scpi,
    },
    Entry {
        name: BLUEZ_GATT,
        link: LinkKind::Command,
        build: bluez,
    },
    Entry {
        name: PASSIVE_NET,
        link: LinkKind::Command,
        build: net,
    },
];

/// A table the registry knows.
pub struct SafetyTable {
    /// The link kind the table was written for.
    pub link: LinkKind,
    /// The table.
    pub check: Box<dyn WriteCheck>,
}

/// The built-in table called `name`: `None` for a name the registry does not
/// hold, and then the caller denies all writes.
///
/// # Errors
///
/// The compiled-in table text does not load (caught in the tests).
pub fn safety_table(name: &str) -> Result<Option<SafetyTable>, String> {
    let Some(entry) = REGISTRY.iter().find(|e| e.name == name) else {
        return Ok(None);
    };
    let check = (entry.build)().map_err(|e| format!("driver safety table {name}: {e}"))?;
    Ok(Some(SafetyTable {
        link: entry.link,
        check,
    }))
}

/// The names the registry holds.
pub fn safety_table_names() -> impl Iterator<Item = &'static str> {
    REGISTRY.iter().map(|e| e.name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CommandClass, CommandRequest, WriteClass, WriteRequest};
    use sawbones_driver_protocol::manifest::{CommandEffect, Manifest};
    use sawbones_instrument::ConfigEffect;

    const OWON: &str = include_str!("../../saw-driver-owon-xdm/manifest.json");
    const PINECIL: &str = include_str!("../../saw-driver-pinecil/manifest.json");
    const NETCHECK: &str = include_str!("../../saw-driver-netcheck/manifest.json");

    fn manifest(text: &str) -> Manifest {
        Manifest::parse(text.as_bytes()).unwrap()
    }

    fn table(m: &Manifest) -> SafetyTable {
        safety_table(m.safety.as_deref().unwrap()).unwrap().unwrap()
    }

    fn command(
        t: &SafetyTable,
        family: &str,
        program: &str,
        argv: &[&str],
    ) -> Result<CommandClass, String> {
        let argv: Vec<String> = argv.iter().map(|a| (*a).to_owned()).collect();
        t.check.check_command(&CommandRequest {
            family,
            command: "x",
            program,
            argv: &argv,
            claimed_effect: CommandEffect::Query,
        })
    }

    #[test]
    fn regression_534_safety_table_unknown_name_is_no_table() {
        assert!(safety_table("no_such_table").unwrap().is_none());
        assert!(safety_table("").unwrap().is_none());
        assert!(safety_table("SCPI_METER").unwrap().is_none());
    }

    #[test]
    fn regression_534_safety_table_every_registered_name_is_a_valid_manifest_name_and_loads() {
        for name in safety_table_names() {
            assert!(
                sawbones_driver_protocol::manifest::valid_name(name),
                "{name}"
            );
            assert!(safety_table(name).unwrap().is_some(), "{name}");
        }
    }

    #[test]
    fn regression_534_safety_table_first_party_manifests_resolve_to_the_same_tables_as_before() {
        // The meter: the SCPI table, on a serial link.
        let m = manifest(OWON);
        assert_eq!(m.safety.as_deref(), Some(SCPI_METER));
        let t = table(&m);
        assert_eq!(t.link, LinkKind::Serial);
        assert!(m.links.contains(&t.link));
        assert!(t.check.dial_table().is_some());
        let idn = t.check.check(&WriteRequest {
            family: "owon.xdm",
            frame: "f",
            bytes: b"*IDN?\n",
            claimed_effect: ConfigEffect::InstrumentOnly,
        });
        assert_eq!(idn, Ok(WriteClass::PureQuery));

        // The iron: the BlueZ table, on a command link.
        let m = manifest(PINECIL);
        assert_eq!(m.safety.as_deref(), Some(BLUEZ_GATT));
        let t = table(&m);
        assert_eq!(t.link, LinkKind::Command);
        assert!(m.links.contains(&t.link));
        let get = command(
            &t,
            "pinecil.v2",
            "busctl",
            &[
                "--system",
                "--json=short",
                "--no-pager",
                "--timeout=3",
                "call",
                "org.bluez",
                "/",
                "org.freedesktop.DBus.ObjectManager",
                "GetManagedObjects",
            ],
        );
        assert_eq!(get, Ok(CommandClass::Query));
        assert!(command(&t, "pinecil.v2", "ethtool", &["-S", "eth0"]).is_err());

        // The network check: the passive-net table, on a command link.
        let m = manifest(NETCHECK);
        assert_eq!(m.safety.as_deref(), Some(PASSIVE_NET));
        let t = table(&m);
        assert_eq!(t.link, LinkKind::Command);
        assert!(m.links.contains(&t.link));
        assert_eq!(
            command(&t, "netcheck.passive", "ethtool", &["-S", "eth0"]),
            Ok(CommandClass::Query)
        );
        assert!(command(
            &t,
            "netcheck.passive",
            "ethtool",
            &["-s", "eth0", "speed", "10"]
        )
        .is_err());
    }

    #[test]
    fn regression_534_safety_table_other_first_party_manifests_name_no_table() {
        for text in [
            include_str!("../../saw-driver-ld2410/manifest.json"),
            include_str!("../../saw-driver-sysfs-sensors/manifest.json"),
            include_str!("../../saw-driver-serial-tap/manifest.json"),
            include_str!("../../saw-driver-brain/manifest.json"),
        ] {
            assert_eq!(manifest(text).safety, None);
        }
    }
}
