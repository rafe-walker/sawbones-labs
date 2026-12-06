//! The safety table for SCPI bench meters, as a [`WriteCheck`] (#534,
//! `docs/driver-contract.md` section 3.2).
//!
//! The data is `standards/driver-safety-scpi-meter.toml`, compiled in, so it
//! changes only through a reviewed change to a protected path. Every frame a
//! driver asks the daemon to write is judged here, after the manifest's write
//! list has built the bytes and before they reach the link:
//!
//! 1. The bytes must be one printable-ASCII line: no `;`, no `\r`, no `\n`
//!    except the single line ending the daemon added, no other control
//!    byte. (The manifest renderer refuses these too; this is the second
//!    line.)
//! 2. The driver's family must have a table (this one), or nothing is
//!    written.
//! 3. The frame, upper-cased and split into words, must match no forbidden
//!    rule, whatever the manifest says.
//! 4. The frame must be, exactly (case aside), one of the allow-list's frames
//!    or one of its pure queries: anything else is refused, however
//!    harmless it looks (#586).
//! 5. A frame the table lists as a pure query, and the manifest does not
//!    claim changes anything, is [`WriteClass::PureQuery`]; every other
//!    allowed frame is [`WriteClass::Stateful`], so it needs the running
//!    invoke. The manifest can only raise the class.

use serde::Deserialize;

use sawbones_instrument::ConfigEffect;

use crate::broker::{WriteCheck, WriteClass, WriteRequest};
use crate::dial::{DialFile, DialTable};

/// The table, as reviewed.
pub const SCPI_METER_TABLE: &str = include_str!("../../../standards/driver-safety-scpi-meter.toml");

/// Longest frame body judged, in bytes (the manifest's own template limit).
const MAX_BODY: usize = 128;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    id: String,
    #[serde(default)]
    first_word_starts_with: Vec<String>,
    #[serde(default)]
    any_word_starts_with: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Queries {
    pure: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Allow {
    frames: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    schema: u32,
    family: String,
    drivers: Vec<String>,
    forbidden: Vec<Rule>,
    allow: Allow,
    queries: Queries,
    dial: DialFile,
}

/// The SCPI meter safety table.
#[derive(Debug, Clone)]
pub struct ScpiMeterTable {
    drivers: Vec<String>,
    rules: Vec<Rule>,
    allow: Vec<String>,
    pure: Vec<String>,
    dial: DialTable,
}

/// The words of a frame: upper case, split at every character that is not a
/// letter, a digit or `*`.
fn words(body: &str) -> Vec<String> {
    body.to_ascii_uppercase()
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '*'))
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

impl Rule {
    fn matches(&self, words: &[String]) -> bool {
        // A rule with no condition matches nothing: it is a data mistake,
        // and a mistake must not refuse every frame silently, nor allow one.
        if self.first_word_starts_with.is_empty() && self.any_word_starts_with.is_empty() {
            return false;
        }
        let first_ok = self.first_word_starts_with.is_empty()
            || words.first().is_some_and(|w| {
                self.first_word_starts_with
                    .iter()
                    .any(|p| w.starts_with(p.as_str()))
            });
        let any_ok = self.any_word_starts_with.is_empty()
            || words.iter().any(|w| {
                self.any_word_starts_with
                    .iter()
                    .any(|p| w.starts_with(p.as_str()))
            });
        first_ok && any_ok
    }
}

impl ScpiMeterTable {
    /// Reads a table from TOML text.
    ///
    /// # Errors
    ///
    /// Why the text is not a table this code understands.
    pub fn parse(text: &str) -> Result<Self, String> {
        let file: File = toml::from_str(text).map_err(|e| format!("safety table: {e}"))?;
        if file.schema != 1 || file.family != "scpi-meter" {
            return Err("safety table: unknown schema or family".into());
        }
        if file.drivers.is_empty() || file.forbidden.is_empty() {
            return Err("safety table: no drivers or no forbidden rules".into());
        }
        if file
            .forbidden
            .iter()
            .any(|r| r.first_word_starts_with.is_empty() && r.any_word_starts_with.is_empty())
        {
            return Err("safety table: a rule has no condition".into());
        }
        // Words are matched upper-case: a lower-case entry could never match.
        let upper = |v: &Vec<String>| {
            v.iter()
                .all(|s| *s == s.to_ascii_uppercase() && !s.is_empty())
        };
        if !file
            .forbidden
            .iter()
            .all(|r| upper(&r.first_word_starts_with) && upper(&r.any_word_starts_with))
            || !upper(&file.queries.pure)
            || !upper(&file.allow.frames)
        {
            return Err("safety table: entries must be non-empty and upper case".into());
        }
        let dial = DialTable::from_file(file.dial)?;
        // The dial query is read on the meter's link outside any invoke, so
        // it must be a pure query the table lists.
        if !file
            .queries
            .pure
            .iter()
            .any(|q| dial.is_query(format!("{q}\n").as_bytes()))
        {
            return Err("safety table: the dial query is not a pure query".into());
        }
        Ok(Self {
            drivers: file.drivers,
            rules: file.forbidden,
            allow: file.allow.frames,
            pure: file.queries.pure,
            dial,
        })
    }

    /// The dial table (#586): how the daemon reads the dial position from
    /// the meter's own reply.
    pub fn dial(&self) -> &DialTable {
        &self.dial
    }

    /// The table in `standards/`, compiled in.
    ///
    /// # Errors
    ///
    /// Only if the compiled-in file is broken, which a test of this crate
    /// would catch first.
    pub fn builtin() -> Result<Self, String> {
        Self::parse(SCPI_METER_TABLE)
    }

    /// The same table, also governing the driver named `family`. For tests of
    /// the supervisor with the sim driver; a daemon uses [`Self::builtin`].
    #[cfg(feature = "sim-driver")]
    #[must_use]
    pub fn also_governing(mut self, family: &str) -> Self {
        self.drivers.push(family.to_owned());
        self
    }

    /// Whether this table governs the driver named `family`.
    pub fn governs(&self, family: &str) -> bool {
        self.drivers.iter().any(|d| d == family)
    }

    /// The id of the first forbidden rule `body` (one line, no line ending)
    /// matches, if any.
    pub fn forbidden_rule(&self, body: &str) -> Option<&str> {
        let w = words(body);
        self.rules
            .iter()
            .find(|r| r.matches(&w))
            .map(|r| r.id.as_str())
    }

    /// Whether `body` is, exactly (case aside), a frame the allow-list names
    /// or a pure query the table lists. Nothing else may be written.
    pub fn is_allowed(&self, body: &str) -> bool {
        let up = body.to_ascii_uppercase();
        self.pure.contains(&up) || self.allow.contains(&up)
    }

    /// Whether `body` is, exactly (case aside), a pure query the table lists.
    pub fn is_pure_query(&self, body: &str) -> bool {
        let up = body.to_ascii_uppercase();
        self.pure.contains(&up)
    }
}

/// The frame as one line, or why it is not one.
fn one_line(bytes: &[u8]) -> Result<&str, String> {
    let body = bytes
        .strip_suffix(b"\n")
        .ok_or("a frame ends with exactly one line feed")?;
    if body.is_empty() || body.len() > MAX_BODY {
        return Err("a frame is 1 to 128 bytes".into());
    }
    if !body.iter().all(|b| (0x20..=0x7e).contains(b)) || body.contains(&b';') {
        return Err("a frame is printable ASCII with no ';' and no line break".into());
    }
    std::str::from_utf8(body).map_err(|_| "a frame is printable ASCII".into())
}

impl WriteCheck for ScpiMeterTable {
    fn dial_table(&self) -> Option<&DialTable> {
        Some(&self.dial)
    }

    fn check(&self, request: &WriteRequest<'_>) -> Result<WriteClass, String> {
        let body = one_line(request.bytes)?;
        if !self.governs(request.family) {
            return Err("no safety table for this family".into());
        }
        if let Some(rule) = self.forbidden_rule(body) {
            return Err(format!("refused by the safety table ({rule})"));
        }
        if !self.is_allowed(body) {
            return Err("refused by the safety table (not on the allow-list)".into());
        }
        // The manifest can raise a class and never lower it.
        if self.is_pure_query(body) && request.claimed_effect == ConfigEffect::InstrumentOnly {
            Ok(WriteClass::PureQuery)
        } else {
            Ok(WriteClass::Stateful)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> ScpiMeterTable {
        ScpiMeterTable::builtin().unwrap()
    }

    fn req<'a>(bytes: &'a [u8], effect: ConfigEffect) -> WriteRequest<'a> {
        WriteRequest {
            family: "owon.xdm",
            frame: "f",
            bytes,
            claimed_effect: effect,
        }
    }

    fn judge(frame: &str) -> Result<WriteClass, String> {
        let mut bytes = frame.as_bytes().to_vec();
        bytes.push(b'\n');
        table().check(&req(&bytes, ConfigEffect::InstrumentOnly))
    }

    #[test]
    fn the_compiled_in_table_parses() {
        let t = table();
        assert!(t.governs("owon.xdm"));
        assert!(!t.governs("owon.other"));
    }

    #[test]
    fn every_stimulus_frame_is_forbidden_in_every_spelling() {
        let frames = [
            "CONF:RES",
            "conf:res",
            "Conf:Res",
            concat!("CONFigure:RESIS", "TANCE"),
            ":CONF:RES",
            "CONF RES",
            "CONF:FRES",
            concat!("CONFigure:FRESIS", "TANCE"),
            "CONF:CONT",
            "CONFigure:CONTinuity",
            "CONF:DIOD",
            "CONFigure:DIODe",
            "CONF:CAP",
            "CONFigure:CAPacitance",
            "CONF:CURR:DC",
            "CONF:CURR:AC",
            "conf:curr:dc",
            "CONFigure:CURRent:DC",
            "MEAS:RES?",
            "meas:res?",
            concat!("MEASure:RESIS", "TANCE?"),
            "MEAS:FRES?",
            "MEAS:CONT?",
            "MEAS:DIOD?",
            "MEAS:CAP?",
            "MEAS:CURR:DC?",
            "meas:curr:ac?",
            "MEASure:CURRent:DC?",
            "FUNC \"RES\"",
            "FUNC RES",
            "SENS:FUNC \"CURR:DC\"",
            "*RST",
            "*rst",
            "*RCL 1",
            "*RCL1",
            "*rcl 0",
            "SYST:PRES",
            "syst:pres",
            "SYSTem:PRESet",
            "CAL:START",
            "CALibration:ZERO",
            "cal:secure:state off",
            "CALC:FUNC AVER",
        ];
        for f in frames {
            let r = judge(f);
            assert!(r.is_err(), "{f} must be refused, got {r:?}");
        }
    }

    #[test]
    fn the_meters_own_frames_pass_with_the_right_class() {
        for q in [
            "*IDN?", "FUNC?", "FUNC2?", "MEAS1?", "MEAS2?", "RANGE1?", "AUTO1?", "RATE?",
        ] {
            assert_eq!(judge(q), Ok(WriteClass::PureQuery), "{q}");
        }
        // Lower case still is that query.
        assert_eq!(judge("func?"), Ok(WriteClass::PureQuery));
        for s in [
            "CONF:VOLT:DC",
            "CONF:VOLT:AC",
            "CONF:FREQ",
            "CONF:PER",
            "CONF:TEMP:RTD",
            "RANGE 1",
            "RANGE 7",
            "AUTO",
            "RATE S",
            "RATE M",
            "RATE F",
        ] {
            assert_eq!(judge(s), Ok(WriteClass::Stateful), "{s}");
        }
    }

    #[test]
    fn regression_586_a_frame_not_on_the_allow_list_is_refused() {
        // None of these is on the deny-list; none is on the allow-list.
        for f in [
            "CONF:RE",
            "CONF:R",
            "TRIG",
            "TRIG:SOUR IMM",
            "INIT",
            concat!("*S", "AV 1"),
            concat!("*S", "AV"),
            "MEM",
            "MEM:STAT:DEL 1",
            "READ?",
            "FETC?",
            concat!("CONFigure:VOL", "Tage:DC"),
            "CONF:VOLT:DC ",
            " CONF:VOLT:DC",
            "CONF:VOLT:DC 5",
            "CONF:VOLT",
            "CONF",
            "RANGE 0",
            "RANGE 8",
            "RANGE",
            "RATE X",
            "RATE",
            "AUTO 1",
            "SYST:LOC",
            "SYST:REM",
            "DISP:TEXT \"X\"",
            "*OPC",
            "*CLS",
            "*WAI",
        ] {
            let r = judge(f);
            assert!(r.is_err(), "{f} must be refused, got {r:?}");
        }
        // The exact frames the meter driver uses, in any case, still pass.
        for f in ["conf:volt:dc", "Conf:Temp:Rtd", "range 7", "auto", "rate f"] {
            assert_eq!(judge(f), Ok(WriteClass::Stateful), "{f}");
        }
    }

    #[test]
    fn the_owon_manifests_frames_are_all_on_the_allow_list() {
        let m = sawbones_driver_protocol::Manifest::parse(
            include_str!("../../saw-driver-owon-xdm/manifest.json").as_bytes(),
        )
        .unwrap();
        let t = table();
        for w in &m.writes {
            if w.slots.is_empty() {
                assert!(t.is_allowed(&w.template), "{}", w.template);
            }
        }
        for n in 1..=7 {
            assert!(t.is_allowed(&format!("RANGE {n}")));
        }
        for r in ["S", "M", "F"] {
            assert!(t.is_allowed(&format!("RATE {r}")));
        }
    }

    #[test]
    fn a_manifest_can_raise_a_class_and_never_lower_it() {
        let t = table();
        // A query the manifest says applies a stimulus is no longer pure.
        let q = t.check(&req(b"*IDN?\n", ConfigEffect::AppliesStimulus));
        assert_eq!(q, Ok(WriteClass::Stateful));
        // A stimulus frame the manifest calls instrument_only is refused.
        let c = t.check(&req(b"CONF:RES\n", ConfigEffect::InstrumentOnly));
        assert!(c.is_err());
        let c = t.check(&req(b"MEAS:CURR:DC?\n", ConfigEffect::InstrumentOnly));
        assert!(c.is_err());
    }

    #[test]
    fn one_frame_is_one_command() {
        for bytes in [
            &b"*IDN?;*RST\n"[..],
            b"FUNC?;FUNC?\n",
            b"FUNC?\r\n",
            b"FUNC?\nFUNC?\n",
            b"FUNC?\r*RST\n",
            b"FUNC?\x00\n",
            b"FUNC?\x1b\n",
            b"FUNC?\xc3\xa9\n",
            b"FUNC?",
            b"\n",
            b"",
        ] {
            let r = table().check(&req(bytes, ConfigEffect::InstrumentOnly));
            assert!(r.is_err(), "{bytes:?} must be refused");
        }
        let long = format!("{}\n", "A".repeat(129));
        assert!(table()
            .check(&req(long.as_bytes(), ConfigEffect::InstrumentOnly))
            .is_err());
    }

    /// A manifest that lists every frame as `instrument_only`, as a careless
    /// or hostile author would: the table must still refuse the stimulus ones.
    fn lenient_manifest() -> sawbones_driver_protocol::Manifest {
        let frames = [
            ("conf_res", "CONF:RES"),
            ("conf_res_lower", "conf:res"),
            ("conf_res_long", concat!("CONFigure:RESIS", "TANCE")),
            ("conf_fres", "CONF:FRES"),
            ("conf_cont", "CONF:CONT"),
            ("conf_diod", "CONF:DIOD"),
            ("conf_cap", "CONF:CAP"),
            ("conf_curr", "CONF:CURR:DC"),
            ("meas_res", "MEAS:RES?"),
            ("meas_curr", "MEAS:CURR:DC?"),
            ("meas_curr_lower", "meas:curr:ac?"),
            ("rst", "*RST"),
            ("rst_lower", "*rst"),
            ("rcl", "*RCL 1"),
            ("pres", "SYST:PRES"),
            ("cal", "CAL:START"),
            ("range3", "RANGE 3"),
            ("idn", "*IDN?"),
        ];
        let writes: Vec<String> = frames
            .iter()
            .map(|(n, t)| {
                format!(
                    r#"{{"name":"{n}","template":"{t}","slots":[],"effect":"instrument_only","setting":null}}"#
                )
            })
            .collect();
        let text = format!(
            r#"{{"schema":1,"driver":{{"name":"owon.xdm","version":"0.1.0","protocol_min":{{"major":1,"minor":0}},"protocol_max":{{"major":1,"minor":0}},"license":"x","source_repository":"x","source_commit":"x"}},
            "families":[{{"model":"M","probe":"p"}}],"links":["serial"],
            "channels":[{{"name":"primary","quantity":"volt_dc","unit":"V","min":null,"max":null,"resolution":null,"accuracy":null}}],
            "settings":[],"writes":[{}]}}"#,
            writes.join(",")
        );
        sawbones_driver_protocol::Manifest::parse(text.as_bytes()).unwrap()
    }

    fn links() -> crate::broker::LinkSet {
        use sawbones_instrument::ScriptedLink;
        crate::broker::LinkSet::new().with(
            "port",
            crate::broker::HostLink::Serial(Box::new(ScriptedLink::new(vec![]))),
        )
    }

    fn call(
        set: &mut crate::broker::LinkSet,
        m: &sawbones_driver_protocol::Manifest,
        frame: &str,
        running: Option<u64>,
        invoke: Option<u64>,
    ) -> (sawbones_driver_protocol::LinkResult, bool) {
        set.handle_call(
            m,
            &table(),
            running,
            "port",
            invoke,
            &sawbones_driver_protocol::LinkRequest::Write {
                frame: frame.into(),
                args: vec![],
            },
        )
    }

    #[test]
    fn regression_534_stimulus_frames_are_refused_even_when_the_manifest_lists_them_instrument_only(
    ) {
        use sawbones_driver_protocol::LinkResult;
        let m = lenient_manifest();
        for frame in [
            "conf_res",
            "conf_res_lower",
            "conf_res_long",
            "conf_fres",
            "conf_cont",
            "conf_diod",
            "conf_cap",
            "conf_curr",
            "meas_res",
            "meas_curr",
            "meas_curr_lower",
            "rst",
            "rst_lower",
            "rcl",
            "pres",
            "cal",
        ] {
            // Not even inside the running invoke, and not as a query.
            let mut set = links();
            let (result, refused) = call(&mut set, &m, frame, Some(7), Some(7));
            assert!(
                refused && matches!(result, LinkResult::Refused { .. }),
                "{frame}: {result:?}"
            );
        }
    }

    #[test]
    fn regression_534_a_write_outside_an_invoke_is_refused_unless_it_is_a_pure_query() {
        use sawbones_driver_protocol::LinkResult;
        let m = lenient_manifest();
        let mut set = links();
        // A state change with no invoke, or the wrong one: refused.
        for (running, invoke) in [
            (None, None),
            (Some(7), None),
            (Some(7), Some(6)),
            (None, Some(7)),
        ] {
            let (result, refused) = call(&mut set, &m, "range3", running, invoke);
            assert!(refused && matches!(result, LinkResult::Refused { .. }));
        }
        // Inside the running invoke it passes (the scripted link takes any
        // write).
        let (result, refused) = call(&mut set, &m, "range3", Some(7), Some(7));
        assert!(!refused, "{result:?}");
        // A pure query passes anywhere.
        let (result, refused) = call(&mut set, &m, "idn", None, None);
        assert!(!refused, "{result:?}");
    }

    #[test]
    fn regression_534_a_joined_frame_is_refused() {
        use sawbones_driver_protocol::{LinkRequest, LinkResult};
        // A slot value that carries a second command, a line break or a
        // control byte is refused before the table is asked.
        let text = r#"{"schema":1,"driver":{"name":"owon.xdm","version":"0.1.0","protocol_min":{"major":1,"minor":0},"protocol_max":{"major":1,"minor":0},"license":"x","source_repository":"x","source_commit":"x"},
          "families":[{"model":"M","probe":"p"}],"links":["serial"],"channels":[],"settings":[],
          "writes":[{"name":"rate","template":"RATE {r}","slots":[{"kind":"word","name":"r","values":["S","M"]}],"effect":"instrument_only","setting":null}]}"#;
        let m = sawbones_driver_protocol::Manifest::parse(text.as_bytes()).unwrap();
        for arg in ["S;*RST", "S\n*RST", "S\r", "S\u{0}", "S *RST", "s"] {
            let mut set = links();
            let (result, refused) = set.handle_call(
                &m,
                &table(),
                Some(1),
                "port",
                Some(1),
                &LinkRequest::Write {
                    frame: "rate".into(),
                    args: vec![arg.to_owned()],
                },
            );
            assert!(
                refused && matches!(result, LinkResult::Refused { .. }),
                "{arg:?}: {result:?}"
            );
        }
        // And the table itself refuses a joined frame whatever built it.
        for joined in ["RATE S;RATE M", "*IDN?;*RST", "RATE S\n*RST"] {
            let bytes = format!("{joined}\n");
            assert!(table()
                .check(&req(bytes.as_bytes(), ConfigEffect::InstrumentOnly))
                .is_err());
        }
    }

    #[test]
    fn a_family_without_a_table_writes_nothing() {
        let mut r = req(b"*IDN?\n", ConfigEffect::InstrumentOnly);
        r.family = "someone.else";
        assert!(table().check(&r).is_err());
    }

    #[test]
    fn a_broken_table_is_refused_not_half_read() {
        let ok = SCPI_METER_TABLE;
        for bad in [
            ok.replace("schema = 1", "schema = 2"),
            ok.replace("family = \"scpi-meter\"", "family = \"x\""),
            ok.replace("drivers = [\"owon.xdm\"]", "drivers = []"),
            ok.replace("\"*IDN?\"", "\"*idn?\""),
            format!("{ok}\n[[forbidden]]\nid = \"empty\"\n"),
            format!("{ok}\nsurprise = 1\n"),
            ok.replace("\"AUTO\",", "\"auto\","),
        ] {
            assert!(ScpiMeterTable::parse(&bad).is_err());
        }
    }
}
