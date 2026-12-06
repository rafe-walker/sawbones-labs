//! The dial check (#586, `docs/driver-contract.md` section 3.2).
//!
//! A driver reports the meter's dial position with every read, but a driver
//! is untrusted. The daemon forwards every byte on the meter's link, so it
//! keeps the raw reply to the dial query (`FUNC?`), parses it here with a
//! strict, bounded parser and uses its own value. The function-name table is
//! reviewed data, the `[dial]` section of
//! `standards/driver-safety-scpi-meter.toml`; this code is generic to that
//! family and names no instrument.

use serde::Deserialize;

use sawbones_instrument::ConfigEffect;

/// Longest reply line parsed, in bytes (line ending included). A longer line
/// is unknown.
pub const MAX_REPLY: usize = 32;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DialFile {
    query: String,
    function: Vec<FunctionFile>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct FunctionFile {
    name: String,
    replies: Vec<String>,
    effect: String,
}

/// One function the dial can be on, as the table lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialFunction {
    /// The value of the manifest's `function` setting.
    pub name: String,
    /// What a range or rate change does with the dial here.
    pub effect: ConfigEffect,
    replies: Vec<String>,
}

/// The dial table: the pure query that asks, and the functions its reply can
/// name.
#[derive(Debug, Clone)]
pub struct DialTable {
    query: Vec<u8>,
    functions: Vec<DialFunction>,
}

/// What the daemon concluded from the raw replies of one poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostDial<'a> {
    /// The function the meter said it is on, as the table names it.
    pub name: &'a str,
    /// Its effect class in the table.
    pub effect: ConfigEffect,
}

fn normalised(line: &[u8]) -> Option<String> {
    if line.len() > MAX_REPLY {
        return None;
    }
    let mut s = line;
    if let [rest @ .., b'\n'] = s {
        s = rest;
    }
    if let [rest @ .., b'\r'] = s {
        s = rest;
    }
    s = s.trim_ascii();
    if let [b'"', inner @ .., b'"'] = s {
        s = inner.trim_ascii();
    }
    if s.is_empty() || !s.iter().all(|b| (0x20..0x7f).contains(b)) {
        return None;
    }
    Some(
        s.iter()
            .map(|&b| match b.to_ascii_uppercase() {
                b':' => ' ',
                other => char::from(other),
            })
            .collect(),
    )
}

impl DialTable {
    pub(crate) fn from_file(file: DialFile) -> Result<Self, String> {
        let bad = |why: &str| Err(format!("dial table: {why}"));
        if file.query.is_empty()
            || file.query != file.query.to_ascii_uppercase()
            || !file.query.bytes().all(|b| (0x21..0x7f).contains(&b))
            || file.query.contains(';')
        {
            return bad("the query is one upper-case printable word");
        }
        if file.function.is_empty() {
            return bad("no functions");
        }
        let mut functions: Vec<DialFunction> = Vec::new();
        for f in file.function {
            let effect = match f.effect.as_str() {
                "instrument_only" => ConfigEffect::InstrumentOnly,
                "applies_stimulus" => ConfigEffect::AppliesStimulus,
                _ => return bad("unknown effect"),
            };
            if f.name.is_empty() || f.replies.is_empty() {
                return bad("a function has no name or no replies");
            }
            for r in &f.replies {
                let ok = normalised(r.as_bytes()).as_deref() == Some(r.as_str());
                let dup = functions.iter().any(|g| g.replies.contains(r));
                if !ok || dup {
                    return bad("a reply is not in normal form, or is listed twice");
                }
            }
            if functions.iter().any(|g| g.name == f.name) {
                return bad("a function is listed twice");
            }
            functions.push(DialFunction {
                name: f.name,
                effect,
                replies: f.replies,
            });
        }
        let mut query = file.query.into_bytes();
        query.push(b'\n');
        Ok(Self { query, functions })
    }

    /// Whether `frame` (the bytes the daemon wrote, with the line ending) is
    /// the dial query.
    pub fn is_query(&self, frame: &[u8]) -> bool {
        frame.eq_ignore_ascii_case(&self.query)
    }

    /// The function one reply line names. Unknown text is `None`.
    pub fn parse_reply(&self, line: &[u8]) -> Option<&DialFunction> {
        let text = normalised(line)?;
        self.functions.iter().find(|f| f.replies.contains(&text))
    }

    /// The function the raw replies of one poll agree on. No reply, an
    /// unknown reply, or two replies that name different functions (the dial
    /// moved) are `None`.
    pub fn from_replies<'a>(&'a self, replies: &[Vec<u8>]) -> Option<HostDial<'a>> {
        let mut found: Option<&DialFunction> = None;
        for line in replies {
            let f = self.parse_reply(line)?;
            if found.is_some_and(|g| g.name != f.name) {
                return None;
            }
            found = Some(f);
        }
        found.map(|f| HostDial {
            name: &f.name,
            effect: f.effect,
        })
    }
}

/// The verdict on one poll's dial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DialVerdict {
    /// The effect class to use: `None` is unknown, the most restricted case.
    pub effect: Option<ConfigEffect>,
    /// The driver named a dial the daemon's own reading does not support: a
    /// refusal-class health event.
    pub disagreed: bool,
}

/// Judges the dial a driver reported against the raw replies the daemon
/// saw. `clean` is false if the exchange was ambiguous (see the broker's
/// track). `manifest_effect` is the admitted manifest's class for a function
/// name (`None` if the name is not a value of the setting); the higher of
/// it and the table's class is used.
pub fn judge(
    table: &DialTable,
    reported: Option<&str>,
    replies: &[Vec<u8>],
    clean: bool,
    manifest_effect: impl Fn(&str) -> Option<ConfigEffect>,
) -> DialVerdict {
    let unknown = |disagreed| DialVerdict {
        effect: None,
        disagreed,
    };
    let Some(reported) = reported else {
        // The driver itself does not know (a failed read, a moved dial).
        return unknown(false);
    };
    if !clean {
        // The exchange was ambiguous: unknown, and the driver is not accused.
        return unknown(false);
    }
    let Some(host) = table.from_replies(replies) else {
        // No reply, or one the table cannot read: unknown, no accusation.
        return unknown(false);
    };
    if host.name != reported {
        // A clean, unambiguous reading that contradicts the driver.
        return unknown(true);
    }
    let Some(manifest) = manifest_effect(host.name) else {
        return unknown(false);
    };
    let effect = if host.effect == ConfigEffect::AppliesStimulus
        || manifest == ConfigEffect::AppliesStimulus
    {
        ConfigEffect::AppliesStimulus
    } else {
        ConfigEffect::InstrumentOnly
    };
    DialVerdict {
        effect: Some(effect),
        disagreed: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scpi::ScpiMeterTable;

    fn table() -> DialTable {
        ScpiMeterTable::builtin().unwrap().dial().clone()
    }

    fn manifest_says(_: &str) -> Option<ConfigEffect> {
        Some(ConfigEffect::InstrumentOnly)
    }

    #[test]
    fn the_reviewed_table_reads_every_reply_form() {
        let t = table();
        for (reply, name, effect) in [
            ("VOLT DC\r\n", "volt_dc", ConfigEffect::InstrumentOnly),
            ("\"volt\"\r\n", "volt_dc", ConfigEffect::InstrumentOnly),
            ("VOLT:AC\r", "volt_ac", ConfigEffect::InstrumentOnly),
            ("RES\r\n", "res", ConfigEffect::AppliesStimulus),
            ("CURR AC\r\n", "curr_ac", ConfigEffect::AppliesStimulus),
            ("diode\r\n", "diode", ConfigEffect::AppliesStimulus),
            ("CAP\r\n", "cap", ConfigEffect::AppliesStimulus),
            ("PERI\r\n", "period", ConfigEffect::InstrumentOnly),
        ] {
            let f = t.parse_reply(reply.as_bytes()).unwrap();
            assert_eq!((f.name.as_str(), f.effect), (name, effect), "{reply}");
        }
    }

    #[test]
    fn unknown_text_is_unknown() {
        let t = table();
        for reply in [
            &b""[..],
            b"\r\n",
            b"NONe\r\n",
            b"RESISTANCE\r\n",
            b"RES;VOLT\r\n",
            b"VOLT DC DC\r\n",
            b"VOL\r\n",
            b"RES\x00\r\n",
            b"\xffRES\r\n",
            &[b'R'; 200],
        ] {
            assert!(t.parse_reply(reply).is_none(), "{reply:?}");
        }
    }

    #[test]
    fn the_query_is_matched_exactly() {
        let t = table();
        assert!(t.is_query(b"FUNC?\n"));
        assert!(t.is_query(b"func?\n"));
        assert!(!t.is_query(b"FUNC2?\n"));
        assert!(!t.is_query(b"FUNC?"));
    }

    #[test]
    fn agreement_gives_the_tables_effect() {
        let t = table();
        let v = judge(
            &t,
            Some("volt_dc"),
            &[b"VOLT DC\r\n".to_vec()],
            true,
            manifest_says,
        );
        assert_eq!(
            v,
            DialVerdict {
                effect: Some(ConfigEffect::InstrumentOnly),
                disagreed: false
            }
        );
        let v = judge(&t, Some("res"), &[b"RES\r\n".to_vec()], true, manifest_says);
        assert_eq!(v.effect, Some(ConfigEffect::AppliesStimulus));
        assert!(!v.disagreed);
    }

    #[test]
    fn disagreement_and_missing_replies_are_unknown() {
        let t = table();
        let lie = judge(
            &t,
            Some("volt_dc"),
            &[b"RES\r\n".to_vec()],
            true,
            manifest_says,
        );
        assert_eq!(
            lie,
            DialVerdict {
                effect: None,
                disagreed: true
            }
        );
        // No reply seen: unknown, and not an accusation.
        let none = judge(&t, Some("volt_dc"), &[], true, manifest_says);
        assert_eq!(
            none,
            DialVerdict {
                effect: None,
                disagreed: false
            }
        );
        // The driver says unknown: unknown.
        let honest = judge(&t, None, &[b"VOLT DC\r\n".to_vec()], true, manifest_says);
        assert_eq!(honest.effect, None);
        // Garbage, or two replies that differ: unknown.
        assert_eq!(
            judge(
                &t,
                Some("volt_dc"),
                &[b"???\r\n".to_vec()],
                true,
                manifest_says
            )
            .effect,
            None
        );
        let moved = [b"VOLT DC\r\n".to_vec(), b"RES\r\n".to_vec()];
        assert_eq!(
            judge(&t, Some("volt_dc"), &moved, true, manifest_says).effect,
            None
        );
    }

    #[test]
    fn a_manifest_can_raise_the_class_and_never_lower_it() {
        let t = table();
        let raised = judge(&t, Some("volt_dc"), &[b"VOLT\r\n".to_vec()], true, |_| {
            Some(ConfigEffect::AppliesStimulus)
        });
        assert_eq!(raised.effect, Some(ConfigEffect::AppliesStimulus));
        let not_lowered = judge(&t, Some("res"), &[b"RES\r\n".to_vec()], true, manifest_says);
        assert_eq!(not_lowered.effect, Some(ConfigEffect::AppliesStimulus));
        // A name the manifest does not have is unknown.
        let none = judge(&t, Some("volt_dc"), &[b"VOLT\r\n".to_vec()], true, |_| None);
        assert_eq!(none.effect, None);
    }

    #[test]
    fn an_ambiguous_exchange_is_unknown_and_accuses_nobody() {
        let t = table();
        // The same reply that would be a lie on a clean track.
        let v = judge(
            &t,
            Some("volt_dc"),
            &[b"RES\r\n".to_vec()],
            false,
            manifest_says,
        );
        assert_eq!(
            v,
            DialVerdict {
                effect: None,
                disagreed: false
            }
        );
        // An unreadable reply on a clean track is unknown, not a parse.
        let v = judge(
            &t,
            Some("volt_dc"),
            &[b"???\r\n".to_vec()],
            true,
            manifest_says,
        );
        assert!(!v.disagreed);
    }
}
