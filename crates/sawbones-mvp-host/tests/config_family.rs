//! #534 step 9b.5: the golden text of a configuration with one instrument of
//! every family, so that making the family a validated name changes no byte
//! of what the owner has signed (the canonical text) and no word of what
//! `inventory` and `describe` print.

use serde_json::{json, Value};

use sawbones_mcp::store::Store;
use sawbones_mvp_host::canonical::canonical_with;
use sawbones_mvp_host::config;
use sawbones_mvp_host::latch::HostLatch;
use sawbones_mvp_host::sim::SimWorld;
use sawbones_mvp_host::Bench;
use sawbones_reading::UtcNanos;

const H1: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const H2: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// The six `driver_*` keys of the instrument `id`.
fn driver_keys(id: &str) -> String {
    format!(
        "driver = \"drv.{id}\"\ndriver_version = \"1.0.0\"\ndriver_exe = \"/opt/drivers/{id}/exe\"\ndriver_exe_sha256 = \"{H1}\"\ndriver_manifest = \"/opt/drivers/{id}/manifest.json\"\ndriver_manifest_sha256 = \"{H2}\"\n"
    )
}

/// One instrument of every kind, out of id order, some with a driver entry
/// and some without, with the keys each kind typically takes.
fn all_kinds() -> String {
    let mut t = String::from(
        "unit_id = \"bench-1\"\nconfig_serial = 3\n\n[host]\npoll_ms = 1000\nhistory = 16\nallow_stimulus = false\nmax_volts = \"12\"\nusb_sys_root = \"/sys\"\ntime_source = \"real_time_clock\"\nheartbeat_s = 60\n",
    );
    let mut add = |body: &str, driver: Option<&str>| {
        t.push_str("\n[[instrument]]\n");
        t.push_str(body);
        if let Some(id) = driver {
            t.push_str(&driver_keys(id));
        }
    };
    add(
        "id = \"usbpower\"\nkind = \"km003c\"\ndiscover = \"/sys/class/hwmon\"\npoll_ms = 250\n",
        Some("usbpower"),
    );
    add(
        "id = \"meter\"\nkind = \"xdm1241\"\nlabel = \"bench-meter\"\nport = \"/dev/ttyUSB0\"\nmark_set = \"2026-12-01\"\ntemp_unit = \"celsius\"\nopen_resets_device = \"no\"\n",
        Some("meter"),
    );
    add(
        "id = \"climate\"\nkind = \"sht45\"\nsysfs = \"/sys/bus/i2c/devices/1-0044\"\n",
        Some("climate"),
    );
    add(
        "id = \"probe\"\nkind = \"ds18b20\"\nsysfs = \"/sys/bus/w1/devices/28-00000000abcd\"\n",
        None,
    );
    add(
        "id = \"dht\"\nkind = \"dht22\"\nsysfs = \"/sys/bus/iio/devices/iio:device0\"\n",
        None,
    );
    add(
        "id = \"accel\"\nkind = \"accel\"\nsysfs = \"/sys/bus/iio/devices/iio:device1\"\n",
        Some("accel"),
    );
    add(
        "id = \"radar\"\nkind = \"ld2410\"\nport = \"/dev/ttyUSB2\"\nmark_set = \"2026-12-01\"\n",
        Some("radar"),
    );
    add("id = \"brain\"\nkind = \"brain\"\n", Some("brain"));
    add(
        "id = \"iron\"\nkind = \"pinecil\"\naddress = \"00:00:00:00:00:01\"\n",
        Some("iron"),
    );
    add(
        "id = \"solar_tap\"\nkind = \"serial_tap\"\nlabel = \"solar-tap\"\nport = \"/dev/ttyUSB3\"\nmark_set = \"2026-12-01\"\nrole = \"inverter\"\nmax_seconds = 3600\nmax_bytes = 1000000\n",
        Some("solar_tap"),
    );
    add(
        "id = \"lan\"\nkind = \"netcheck\"\ninterface = \"eth0\"\n",
        Some("lan"),
    );
    t.push_str("\n[[pair]]\nname = \"temps\"\na = \"climate/temp\"\nb = \"probe/probe\"\nrelative_ppm = 0\nabsolute = \"0.5\"\nmax_skew_ms = 2000\n");
    t
}

/// What the owner signs for [`all_kinds`]. `<D>` stands for the six driver
/// lines of the instrument named in the line before it.
const GOLDEN: &str = "sawbones-config canonical v3
unit_id bench-1
config_serial 3
daemon principal alice 1000
host poll_ms 1000
host history 16
host allow_stimulus false
host max_volts 12
host usb_sys_root /sys
host time_source real_time_clock
host heartbeat_s 60
instrument accel kind accel
instrument accel label accel
instrument accel poll_ms 1000
instrument accel temp_unit none
instrument accel open_resets_device untested
<D accel>
instrument accel sysfs /sys/bus/iio/devices/iio:device1
instrument accel mark none
instrument brain kind brain
instrument brain label brain
instrument brain poll_ms 1000
instrument brain temp_unit none
instrument brain open_resets_device untested
<D brain>
instrument brain sys_root /sys
instrument brain proc_root /proc
instrument brain mark none
instrument climate kind sht45
instrument climate label climate
instrument climate poll_ms 1000
instrument climate temp_unit none
instrument climate open_resets_device untested
<D climate>
instrument climate sysfs /sys/bus/i2c/devices/1-0044
instrument climate mark none
instrument dht kind dht22
instrument dht label dht
instrument dht poll_ms 1000
instrument dht temp_unit none
instrument dht open_resets_device untested
instrument dht sysfs /sys/bus/iio/devices/iio:device0
instrument dht mark none
instrument iron kind pinecil
instrument iron label iron
instrument iron poll_ms 1000
instrument iron temp_unit none
instrument iron open_resets_device untested
<D iron>
instrument iron adapter hci0
instrument iron address 00:00:00:00:00:01
instrument iron mark none
instrument lan kind netcheck
instrument lan label lan
instrument lan poll_ms 1000
instrument lan temp_unit none
instrument lan open_resets_device untested
<D lan>
instrument lan interface eth0
instrument lan net_root /sys/class/net
instrument lan mark none
instrument meter kind xdm1241
instrument meter label bench-meter
instrument meter poll_ms 1000
instrument meter temp_unit celsius
instrument meter open_resets_device no
<D meter>
instrument meter port /dev/ttyUSB0
instrument meter line 115200-8N1
instrument meter mark ask
instrument meter role none
instrument meter power undeclared
instrument meter power_declared none
instrument meter mark_set 2026-12-01
instrument probe kind ds18b20
instrument probe label probe
instrument probe poll_ms 1000
instrument probe temp_unit none
instrument probe open_resets_device untested
instrument probe sysfs /sys/bus/w1/devices/28-00000000abcd
instrument probe mark none
instrument radar kind ld2410
instrument radar label radar
instrument radar poll_ms 1000
instrument radar temp_unit none
instrument radar open_resets_device untested
<D radar>
instrument radar port /dev/ttyUSB2
instrument radar line 256000-8N1
instrument radar mark ask
instrument radar role none
instrument radar power undeclared
instrument radar power_declared none
instrument radar mark_set 2026-12-01
instrument solar_tap kind serial_tap
instrument solar_tap label solar-tap
instrument solar_tap poll_ms 1000
instrument solar_tap temp_unit none
instrument solar_tap open_resets_device untested
<D solar_tap>
instrument solar_tap port /dev/ttyUSB3
instrument solar_tap line 9600-8N1
instrument solar_tap max_seconds 3600
instrument solar_tap max_bytes 1000000
instrument solar_tap mark never
instrument solar_tap role inverter
instrument solar_tap power undeclared
instrument solar_tap power_declared none
instrument solar_tap mark_set 2026-12-01
instrument usbpower kind km003c
instrument usbpower label usbpower
instrument usbpower poll_ms 250
instrument usbpower temp_unit none
instrument usbpower open_resets_device untested
<D usbpower>
instrument usbpower discover /sys/class/hwmon
instrument usbpower mark none
pair temps a climate/temp
pair temps b probe/probe
pair temps relative_ppm 0
pair temps absolute 0.5
pair temps max_skew_ms 2000
pair temps max_age_ms 3000
";

/// [`GOLDEN`] with each `<D id>` line replaced by that instrument's six
/// driver lines, written out.
fn golden() -> String {
    let mut out = String::new();
    for l in GOLDEN.lines() {
        if let Some(id) = l.strip_prefix("<D ").and_then(|r| r.strip_suffix('>')) {
            for (key, value) in [
                ("driver", format!("drv.{id}")),
                ("driver_version", "1.0.0".to_owned()),
                ("driver_exe", format!("/opt/drivers/{id}/exe")),
                ("driver_exe_sha256", H1.to_owned()),
                (
                    "driver_manifest",
                    format!("/opt/drivers/{id}/manifest.json"),
                ),
                ("driver_manifest_sha256", H2.to_owned()),
            ] {
                out.push_str(&format!("instrument {id} {key} {value}\n"));
            }
        } else {
            out.push_str(l);
            out.push('\n');
        }
    }
    out
}

#[test]
fn regression_534_config_family_canonical_text_of_every_kind_is_pinned() {
    let c = config::parse(&all_kinds()).expect("the fixture parses");
    assert_eq!(c.instruments.len(), 11);
    let text = canonical_with(&c, &[("alice".to_owned(), 1000)]);
    assert_eq!(text, golden());
    // A comment in the file changes no byte of it.
    let again = config::parse(&format!("# a comment\n{}", all_kinds())).unwrap();
    assert_eq!(canonical_with(&again, &[("alice".to_owned(), 1000)]), text);
    assert_eq!(c.digest, again.digest);
}

#[test]
fn regression_534_config_family_every_kind_keeps_its_word() {
    let c = config::parse(&all_kinds()).unwrap();
    let words: Vec<(&str, &str)> = c
        .instruments
        .iter()
        .map(|i| (i.id.as_str(), i.kind.as_str()))
        .collect();
    for (id, kind) in [
        ("usbpower", "km003c"),
        ("meter", "xdm1241"),
        ("climate", "sht45"),
        ("probe", "ds18b20"),
        ("dht", "dht22"),
        ("accel", "accel"),
        ("radar", "ld2410"),
        ("brain", "brain"),
        ("iron", "pinecil"),
        ("solar_tap", "serial_tap"),
        ("lan", "netcheck"),
    ] {
        assert!(words.contains(&(id, kind)), "{id} {kind}: {words:?}");
    }
}

/// The simulated bench has one instrument of every kind: `inventory` rows
/// and `describe` lines carry the kind word of each.
#[test]
fn regression_534_config_family_inventory_and_describe_show_the_kind() {
    let world = SimWorld::new().unwrap();
    let mut b = Bench::sim_seeded(world, UtcNanos::from_unix_nanos(5)).unwrap();
    let mut latch = HostLatch::new();
    let mut ask = |name: &str, args: Value| {
        let mut store = Store::default();
        b.call_tool_result_as("caller", &mut latch, &mut store, name, args)
    };
    let inv = ask("inventory", json!({}));
    assert!(!inv.is_error, "{}", inv.text);
    let rows = inv.structured.as_ref().unwrap()["saw"]["instruments"]
        .as_array()
        .unwrap()
        .clone();
    let expected = [
        ("meter", "xdm1241"),
        ("usbpower", "km003c"),
        ("climate", "sht45"),
        ("probe", "ds18b20"),
        ("dht", "dht22"),
        ("radar", "ld2410"),
        ("accel", "accel"),
        ("solar_tap", "serial_tap"),
        ("lan", "netcheck"),
        ("brain", "brain"),
        ("iron", "pinecil"),
    ];
    assert_eq!(rows.len(), expected.len());
    for (id, kind) in expected {
        let row = rows
            .iter()
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("no row for {id}"));
        assert_eq!(row["kind"], kind, "{id}");
        let d = ask("describe", json!({ "item_id": format!("instrument/{id}") }));
        assert!(!d.is_error, "{id}: {}", d.text);
        // An instrument whose identity is device text answers with that text
        // fenced, and its kind then shows in the structured half only.
        let structured = d
            .structured
            .as_ref()
            .map(Value::to_string)
            .unwrap_or_default();
        assert!(
            d.text.contains(&format!("instrument {id} ({kind}),"))
                || structured.contains(&format!("\"kind\":\"{kind}\"")),
            "{id}: {} {structured}",
            d.text
        );
    }
}

// ---- Part B: the family is a validated name. ----

fn third_party(extra: &str, with_driver: bool) -> String {
    let mut t = format!("[[instrument]]\nid = \"thing\"\nkind = \"acme.scope\"\n{extra}");
    if with_driver {
        t.push_str(&driver_keys("thing"));
    }
    t
}

#[test]
fn regression_534_config_family_unknown_family_with_a_driver_entry_parses_deterministically() {
    let text = third_party("label = \"bench-scope\"\npoll_ms = 500\n", true);
    let c = config::parse(&text).expect("an unknown family with a driver entry parses");
    let i = &c.instruments[0];
    assert_eq!(i.family, "acme.scope");
    assert_eq!(i.kind, config::Kind::Other);
    assert_eq!(i.endpoint, config::Endpoint::Driver);
    assert!(i.port_mark.is_none());
    assert!(i.driver.is_some());
    let a = canonical_with(&c, &[]);
    let b = canonical_with(&config::parse(&format!("# note\n{text}")).unwrap(), &[]);
    assert_eq!(a, b);
    let expected = "sawbones-config canonical v3
unit_id none
config_serial 0
host poll_ms 1000
host history 64
host allow_stimulus false
host max_volts 12
host usb_sys_root /sys
host time_source unknown
host heartbeat_s 60
instrument thing kind acme.scope
instrument thing label bench-scope
instrument thing poll_ms 500
instrument thing temp_unit none
instrument thing open_resets_device untested
<D thing>
instrument thing mark none
";
    let expected: String = expected
        .lines()
        .map(|l| {
            if l == "<D thing>" {
                format!(
                    "instrument thing driver drv.thing\ninstrument thing driver_version 1.0.0\ninstrument thing driver_exe /opt/drivers/thing/exe\ninstrument thing driver_exe_sha256 {H1}\ninstrument thing driver_manifest /opt/drivers/thing/manifest.json\ninstrument thing driver_manifest_sha256 {H2}\n"
                )
            } else {
                format!("{l}\n")
            }
        })
        .collect();
    assert_eq!(a, expected);
}

#[test]
fn regression_534_config_family_unknown_family_without_a_driver_entry_is_refused() {
    let m = config::parse(&third_party("", false))
        .unwrap_err()
        .to_string();
    assert!(
        m.contains("kind acme.scope is not built in") && m.contains("driver_*"),
        "{m}"
    );
    // A partial driver entry is refused too, by the all-six rule.
    let m = config::parse(&third_party("driver = \"drv.thing\"\n", false))
        .unwrap_err()
        .to_string();
    assert!(m.contains("a driver needs all of"), "{m}");
}

#[test]
fn regression_534_config_family_unknown_family_takes_no_endpoint_or_kind_specific_key() {
    for extra in [
        "discover = \"/sys/class/hwmon\"\n",
        "sysfs = \"/sys/x\"\n",
        "port = \"/dev/x\"\n",
        "line = \"9600-8N1\"\n",
        "sys_root = \"/sys\"\n",
        "proc_root = \"/proc\"\n",
        "max_seconds = 10\n",
        "max_bytes = 10\n",
        "address = \"00:00:00:00:00:01\"\n",
        "adapter = \"hci0\"\n",
        "interface = \"eth0\"\n",
        "net_root = \"/sys/class/net\"\n",
        "temp_unit = \"celsius\"\n",
        "open_resets_device = \"no\"\n",
        "mark = \"never\"\n",
        "role = \"inverter\"\n",
        "power = \"none\"\npower_declared = \"2026-12-01\"\n",
        "mark_set = \"2026-12-01\"\n",
    ] {
        let m = config::parse(&third_party(extra, true))
            .expect_err(extra)
            .to_string();
        assert!(
            m.contains("does not apply to kind acme.scope"),
            "{extra}: {m}"
        );
    }
}

#[test]
fn regression_534_config_family_an_invalid_family_name_is_refused() {
    for bad in [
        "",
        "Acme",
        "acme scope",
        "acme/scope",
        "acme-scope",
        "..\\\\x",
        "a\\nb",
        &"a".repeat(33),
    ] {
        let t = format!(
            "[[instrument]]\nid = \"thing\"\nkind = \"{bad}\"\n{}",
            driver_keys("thing")
        );
        let m = config::parse(&t).expect_err(bad).to_string();
        assert!(m.contains("kind is a name of"), "{bad:?}: {m}");
        assert!(
            !m.contains(bad) || bad.is_empty(),
            "the name is not echoed: {m}"
        );
    }
}

#[test]
fn regression_534_config_family_a_known_kind_keeps_its_own_rules() {
    // The keys of a known kind are still refused on another, and an unknown
    // word with a known kind's key and no driver is refused as a family.
    let t = "[[instrument]]\nid = \"m\"\nkind = \"oscilloscope\"\nport = \"/dev/x\"";
    assert!(config::parse(t).is_err());
    let t = "[[instrument]]\nid = \"m\"\nkind = \"brain\"\nport = \"/dev/x\"";
    assert!(config::parse(t)
        .unwrap_err()
        .to_string()
        .contains("does not apply to kind brain"));
}
