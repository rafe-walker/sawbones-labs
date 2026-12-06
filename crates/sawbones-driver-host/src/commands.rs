//! The safety tables for `command` links, as a [`WriteCheck`] (#534, steps 7
//! and 8; `docs/driver-contract.md`, 3.2).
//!
//! The data is under `standards/` (`driver-safety-bluez-gatt.toml` for the
//! Pinecil's Bluetooth reads, `driver-safety-passive-net.toml` for the network
//! checks), compiled in, so it changes only through a reviewed change to a
//! protected path. Every command line a driver asks the daemon to run is
//! judged here, after the manifest's command list has built the argument
//! vector and before anything runs:
//!
//! 1. The program must be one the table names, and every argument one
//!    printable-ASCII word with no `;`.
//! 2. No argument may be a word on the table's forbidden list (a D-Bus
//!    `WriteValue`, `Set` or `Pair`, an `ethtool` change or a cable test),
//!    whatever any manifest says.
//! 3. The argument vector must match one of the table's allowed shapes, and
//!    only those: **anything the table does not list is refused**. A shape
//!    is a list of patterns, one per argument; `*` stands for any run of
//!    characters other than `/` (a lone `*` also refuses a word that starts
//!    with `-`, so a value can never be read as a flag).
//! 4. The shape gives the class: a query, or a link (the Bluetooth
//!    connection the reader cannot read without). The manifest can only
//!    raise the class, and a command classed as a change needs the running
//!    invoke.
//!
//! A family with no table gets no commands at all ([`crate::WriteCheck`]).

use serde::Deserialize;

use crate::broker::{CommandClass, CommandRequest, WriteCheck, WriteClass, WriteRequest};

/// The table for the Pinecil's Bluetooth reads, as reviewed.
pub const BLUEZ_GATT_TABLE: &str = include_str!("../../../standards/driver-safety-bluez-gatt.toml");

/// The table for the passive network checks, as reviewed.
pub const PASSIVE_NET_TABLE: &str =
    include_str!("../../../standards/driver-safety-passive-net.toml");

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Forbidden {
    id: String,
    /// An argument equal to one of these, ignoring case.
    #[serde(default)]
    any_arg_equals: Vec<String>,
    /// An argument starting with one of these, ignoring case.
    #[serde(default)]
    any_arg_starts_with: Vec<String>,
    /// Compare exactly instead of ignoring case: for a tool whose options are
    /// case sensitive (`ethtool -S` reads, `-s` changes).
    #[serde(default)]
    case_sensitive: bool,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum AllowClass {
    Query,
    Link,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Allow {
    id: String,
    class: AllowClass,
    argv: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    schema: u32,
    family: String,
    drivers: Vec<String>,
    programs: Vec<String>,
    forbidden: Vec<Forbidden>,
    allow: Vec<Allow>,
}

/// A safety table for command lines.
#[derive(Debug, Clone)]
pub struct CommandTable {
    family: String,
    drivers: Vec<String>,
    programs: Vec<String>,
    forbidden: Vec<Forbidden>,
    allow: Vec<Allow>,
}

/// Whether `text` matches `pattern`: literal, or with `*` standing for any
/// run of characters other than `/`.
fn glob(pattern: &str, text: &str) -> bool {
    if pattern == "*" {
        return !text.is_empty() && !text.starts_with('-') && !text.contains('/');
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let [first, rest @ ..] = parts.as_slice() else {
        return false;
    };
    let Some(mut remaining) = text.strip_prefix(first) else {
        return false;
    };
    let Some((last, middle)) = rest.split_last() else {
        return remaining.is_empty();
    };
    for part in middle {
        // A run for the `*` before this part, then the part. The run cannot
        // hold a `/`.
        let Some(at) = remaining.find(part) else {
            return false;
        };
        if remaining[..at].contains('/') {
            return false;
        }
        remaining = &remaining[at + part.len()..];
    }
    remaining.len() >= last.len()
        && remaining.ends_with(last)
        && !remaining[..remaining.len() - last.len()].contains('/')
}

fn plain(arg: &str) -> bool {
    !arg.is_empty() && arg.bytes().all(|b| (0x20..=0x7e).contains(&b)) && !arg.contains(';')
}

impl CommandTable {
    /// Reads a table from TOML text.
    ///
    /// # Errors
    ///
    /// Why the text is not a table this code understands.
    pub fn parse(text: &str) -> Result<Self, String> {
        let file: File = toml::from_str(text).map_err(|e| format!("safety table: {e}"))?;
        if file.schema != 1 {
            return Err("safety table: unknown schema".into());
        }
        if file.drivers.is_empty() || file.programs.is_empty() || file.allow.is_empty() {
            return Err("safety table: no drivers, programs or allowed shapes".into());
        }
        if file.forbidden.is_empty() {
            return Err("safety table: no forbidden rules".into());
        }
        if file
            .forbidden
            .iter()
            .any(|f| f.any_arg_equals.is_empty() && f.any_arg_starts_with.is_empty())
        {
            // A rule with no condition would match nothing: a data mistake,
            // and a mistake must not pass as a rule.
            return Err("safety table: a forbidden rule has no condition".into());
        }
        if file.allow.iter().any(|a| a.argv.is_empty()) {
            return Err("safety table: an allowed shape is empty".into());
        }
        Ok(Self {
            family: file.family,
            drivers: file.drivers,
            programs: file.programs,
            forbidden: file.forbidden,
            allow: file.allow,
        })
    }

    /// The Pinecil's Bluetooth table.
    ///
    /// # Errors
    ///
    /// The compiled-in text is not a valid table (a data mistake caught in
    /// the tests).
    pub fn bluez_gatt() -> Result<Self, String> {
        Self::parse(BLUEZ_GATT_TABLE)
    }

    /// The passive network table.
    ///
    /// # Errors
    ///
    /// As [`CommandTable::bluez_gatt`].
    pub fn passive_net() -> Result<Self, String> {
        Self::parse(PASSIVE_NET_TABLE)
    }

    /// The family this table governs, as the file names it.
    pub fn family(&self) -> &str {
        &self.family
    }

    /// The driver names this table governs.
    pub fn drivers(&self) -> &[String] {
        &self.drivers
    }

    /// The names of the shapes this table allows, for the reload report.
    pub fn shape_ids(&self) -> Vec<&str> {
        self.allow.iter().map(|a| a.id.as_str()).collect()
    }

    fn judge(&self, request: &CommandRequest<'_>) -> Result<CommandClass, String> {
        if !self.drivers.iter().any(|d| d == request.family) {
            return Err("no safety table for this driver".into());
        }
        if !self.programs.iter().any(|p| p == request.program) {
            return Err("the table does not allow this program".into());
        }
        if request.argv.is_empty() || !request.argv.iter().all(|a| plain(a)) {
            return Err("command is not plain printable ASCII words".into());
        }
        for rule in &self.forbidden {
            let fold = |t: &str| {
                if rule.case_sensitive {
                    t.to_owned()
                } else {
                    t.to_ascii_lowercase()
                }
            };
            let hit = request.argv.iter().any(|a| {
                let a = fold(a);
                rule.any_arg_equals.iter().any(|w| a == fold(w))
                    || rule
                        .any_arg_starts_with
                        .iter()
                        .any(|w| a.starts_with(&fold(w)))
            });
            if hit {
                return Err(format!("command is forbidden by rule {}", rule.id));
            }
        }
        let shape = self.allow.iter().find(|a| {
            a.argv.len() == request.argv.len()
                && a.argv.iter().zip(request.argv).all(|(p, t)| glob(p, t))
        });
        let Some(shape) = shape else {
            return Err("command is not one of the table's allowed shapes".into());
        };
        Ok(match shape.class {
            AllowClass::Query => CommandClass::Query,
            AllowClass::Link => CommandClass::Link,
        })
    }
}

impl WriteCheck for CommandTable {
    fn check(&self, _request: &WriteRequest<'_>) -> Result<WriteClass, String> {
        // These families have no serial write frames at all.
        Err("this family has no write frames".into())
    }

    fn check_command(&self, request: &CommandRequest<'_>) -> Result<CommandClass, String> {
        self.judge(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sawbones_driver_protocol::CommandEffect;

    fn bluez() -> CommandTable {
        CommandTable::bluez_gatt().unwrap()
    }

    fn net() -> CommandTable {
        CommandTable::passive_net().unwrap()
    }

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    fn busctl_call(path: &str, iface: &str, method: &str, rest: &[&str]) -> Vec<String> {
        let mut v = argv(&[
            "--system",
            "--json=short",
            "--no-pager",
            "--timeout=3",
            "call",
            "org.bluez",
            path,
            iface,
            method,
        ]);
        v.extend(rest.iter().map(|w| (*w).to_owned()));
        v
    }

    fn judge(
        t: &CommandTable,
        family: &str,
        program: &str,
        argv: &[String],
    ) -> Result<CommandClass, String> {
        t.judge(&CommandRequest {
            family,
            command: "x",
            program,
            argv,
            claimed_effect: CommandEffect::Query,
        })
    }

    const DEV: &str = "/org/bluez/hci0/dev_00_00_5E_00_53_01";

    #[test]
    fn both_compiled_in_tables_load() {
        assert_eq!(bluez().family(), "bluez-gatt");
        assert_eq!(net().family(), "passive-net");
        assert_eq!(bluez().drivers(), ["pinecil.v2"]);
        assert_eq!(net().drivers(), ["netcheck.passive"]);
        assert_eq!(
            bluez().shape_ids(),
            [
                "get-managed-objects",
                "read-characteristic",
                "connect-device"
            ]
        );
        assert_eq!(net().shape_ids(), ["statistics"]);
    }

    #[test]
    fn the_globs_never_cross_a_slash_or_read_a_value_as_a_flag() {
        assert!(glob("--timeout=*", "--timeout=3"));
        assert!(!glob("--timeout=*", "--timeout"));
        assert!(glob("/org/bluez/hci*/dev_*", DEV));
        assert!(!glob(
            "/org/bluez/hci*/dev_*",
            &format!("{DEV}/service0010")
        ));
        assert!(glob(
            "/org/bluez/hci*/dev_*/service*/char*",
            &format!("{DEV}/service0010/char0011")
        ));
        assert!(!glob(
            "/org/bluez/hci*/dev_*/service*/char*",
            &format!("{DEV}/service0010/char0011/desc0012")
        ));
        assert!(!glob(
            "/org/bluez/hci*/dev_*/service*/char*",
            "/org/bluez/hci0/x/dev_A/service1/char2"
        ));
        assert!(glob("*", "eth0"));
        assert!(!glob("*", "--help"));
        assert!(!glob("*", "-S"));
        assert!(!glob("*", ""));
        assert!(!glob("*", "a/b"));
        assert!(glob("-S", "-S"));
        assert!(!glob("-S", "-s"));
    }

    #[test]
    fn the_pinecil_may_list_objects_read_a_characteristic_and_connect_and_nothing_else() {
        let t = bluez();
        let f = "pinecil.v2";
        let get = busctl_call(
            "/",
            "org.freedesktop.DBus.ObjectManager",
            "GetManagedObjects",
            &[],
        );
        assert_eq!(judge(&t, f, "busctl", &get), Ok(CommandClass::Query));
        let read = busctl_call(
            &format!("{DEV}/service0010/char0011"),
            "org.bluez.GattCharacteristic1",
            "ReadValue",
            &["a{sv}", "0"],
        );
        assert_eq!(judge(&t, f, "busctl", &read), Ok(CommandClass::Query));
        let connect = busctl_call(DEV, "org.bluez.Device1", "Connect", &[]);
        assert_eq!(judge(&t, f, "busctl", &connect), Ok(CommandClass::Link));
    }

    /// #534 step 7: the Pinecil's table refuses every call that changes
    /// state on the iron or on BlueZ, however the manifest classes it.
    #[test]
    fn regression_534_the_pinecil_table_refuses_every_write_set_and_call_that_changes_state() {
        let t = bluez();
        let f = "pinecil.v2";
        let chr = format!("{DEV}/service0010/char0011");
        let refused = [
            // The tip temperature is a WriteValue on a settings characteristic.
            busctl_call(
                &chr,
                "org.bluez.GattCharacteristic1",
                "WriteValue",
                &["ay", "2", "1", "2", "a{sv}", "0"],
            ),
            busctl_call(
                &chr,
                "org.bluez.GattCharacteristic1",
                "writevalue",
                &["ay", "0", "a{sv}", "0"],
            ),
            busctl_call(
                &chr,
                "org.bluez.GattCharacteristic1",
                "AcquireWrite",
                &["a{sv}", "0"],
            ),
            busctl_call(&chr, "org.bluez.GattCharacteristic1", "StartNotify", &[]),
            busctl_call(&chr, "org.bluez.GattCharacteristic1", "StopNotify", &[]),
            busctl_call(DEV, "org.bluez.Device1", "Pair", &[]),
            busctl_call(DEV, "org.bluez.Device1", "CancelPairing", &[]),
            busctl_call(DEV, "org.bluez.Device1", "Disconnect", &[]),
            busctl_call(
                "/org/bluez/hci0",
                "org.bluez.Adapter1",
                "RemoveDevice",
                &["o", DEV],
            ),
            busctl_call(
                "/org/bluez/hci0",
                "org.bluez.Adapter1",
                "StartDiscovery",
                &[],
            ),
            busctl_call(
                "/org/bluez/hci0",
                "org.bluez.Adapter1",
                "SetDiscoveryFilter",
                &["a{sv}", "0"],
            ),
            busctl_call(
                DEV,
                "org.freedesktop.DBus.Properties",
                "Set",
                &["ssv", "org.bluez.Device1", "Trusted", "b", "true"],
            ),
            busctl_call(DEV, "org.freedesktop.DBus.Properties", "SET", &[]),
            // Other busctl verbs.
            argv(&[
                "--system",
                "set-property",
                "org.bluez",
                DEV,
                "org.bluez.Device1",
                "Trusted",
                "b",
                "true",
            ]),
            argv(&["--system", "emit", DEV, "org.bluez.Device1", "X"]),
            argv(&["--system", "monitor", "org.bluez"]),
            argv(&["--system", "capture"]),
            // A different object, interface or method that is not listed.
            busctl_call(
                "/org/freedesktop/systemd1",
                "org.freedesktop.systemd1.Manager",
                "StartUnit",
                &[],
            ),
            busctl_call(
                &chr,
                "org.bluez.GattCharacteristic1",
                "ReadValueX",
                &["a{sv}", "0"],
            ),
            busctl_call(
                &format!("{chr}/desc0012"),
                "org.bluez.GattDescriptor1",
                "ReadValue",
                &["a{sv}", "0"],
            ),
            busctl_call(
                &chr,
                "org.bluez.GattCharacteristic1",
                "ReadValue",
                &["a{sv}", "0", "extra"],
            ),
            // A word that would end the command and start another, or a flag.
            busctl_call(
                &chr,
                "org.bluez.GattCharacteristic1",
                "ReadValue; reboot",
                &["a{sv}", "0"],
            ),
            busctl_call(
                "/;",
                "org.freedesktop.DBus.ObjectManager",
                "GetManagedObjects",
                &[],
            ),
            argv(&["--help"]),
            argv(&[]),
        ];
        for a in &refused {
            assert!(judge(&t, f, "busctl", a).is_err(), "{a:?}");
        }
        // Another program, another driver.
        let get = busctl_call(
            "/",
            "org.freedesktop.DBus.ObjectManager",
            "GetManagedObjects",
            &[],
        );
        assert!(judge(&t, f, "ethtool", &get).is_err());
        assert!(judge(&t, f, "sh", &get).is_err());
        assert!(judge(&t, "owon.xdm", "busctl", &get).is_err());
        assert!(judge(&t, "sysfs.sensors", "busctl", &get).is_err());
    }

    /// #534 step 8: the network table lets `ethtool -S <interface>` through,
    /// and nothing that transmits, drops a link or changes the adapter.
    #[test]
    fn regression_534_the_network_table_allows_only_the_statistics_read() {
        let t = net();
        let f = "netcheck.passive";
        assert_eq!(
            judge(&t, f, "ethtool", &argv(&["-S", "eth0"])),
            Ok(CommandClass::Query)
        );
        for a in [
            argv(&["--cable-test", "eth0"]),
            argv(&["--cable-test-tdr", "eth0"]),
            argv(&["-s", "eth0", "speed", "10"]),
            argv(&["--change", "eth0", "autoneg", "off"]),
            argv(&["-r", "eth0"]),
            argv(&["--reset", "eth0", "all"]),
            argv(&["-E", "eth0"]),
            argv(&["-f", "eth0", "fw.bin"]),
            argv(&["-t", "eth0"]),
            argv(&["--test", "eth0", "offline"]),
            argv(&["-p", "eth0"]),
            argv(&["--identify", "eth0"]),
            argv(&["-K", "eth0", "rx", "off"]),
            argv(&["-A", "eth0", "autoneg", "off"]),
            argv(&["-C", "eth0"]),
            argv(&["-G", "eth0", "rx", "1"]),
            argv(&["-L", "eth0", "combined", "1"]),
            argv(&["--set-eee", "eth0", "eee", "off"]),
            argv(&["-S", "--cable-test"]),
            argv(&["-S", "-s"]),
            argv(&["-S", "eth0", "extra"]),
            argv(&["-S"]),
            argv(&["eth0"]),
            argv(&[]),
            argv(&["-S", "eth0;reboot"]),
            argv(&["-S", "a/b"]),
        ] {
            assert!(judge(&t, f, "ethtool", &a).is_err(), "{a:?}");
        }
        // Not the other tools the network crate wraps.
        for program in ["iperf3", "iw", "ip", "ping", "sh", "busctl"] {
            assert!(
                judge(&t, f, program, &argv(&["-S", "eth0"])).is_err(),
                "{program}"
            );
        }
        assert!(judge(&t, "pinecil.v2", "ethtool", &argv(&["-S", "eth0"])).is_err());
    }

    #[test]
    fn a_table_with_a_rule_that_has_no_condition_is_not_loaded() {
        let text = BLUEZ_GATT_TABLE.replacen("any_arg_equals", "any_arg_equal", 1);
        assert!(CommandTable::parse(&text).is_err());
        assert!(CommandTable::parse("schema = 2").is_err());
    }

    #[test]
    fn a_command_table_never_allows_a_serial_write() {
        let t = bluez();
        let r = t.check(&WriteRequest {
            family: "pinecil.v2",
            frame: "x",
            bytes: b"*IDN?\n",
            claimed_effect: sawbones_instrument::ConfigEffect::InstrumentOnly,
        });
        assert!(r.is_err());
    }
}
