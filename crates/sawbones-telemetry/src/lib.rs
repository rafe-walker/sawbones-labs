//! The one place the S.A.W. formats a `saw1` log line.
//!
//! This follows `docs/saw-telemetry-brief-v1.md`. A line is one record on
//! stderr, in logfmt:
//!
//! ```text
//! saw1 lvl=warn comp=broker ev=spawn.refused inst=a1 decision=refuse reason="no such driver"
//! ```
//!
//! - The first token is `saw1` (the format version), then `lvl=`, `comp=` and
//!   `ev=` (a dotted event name), then context fields in the order they were
//!   added.
//! - A value is double-quoted when it is empty or holds a space, `=` or `"`.
//!   Inside quotes `"` and `\` are escaped with a backslash.
//! - Control and non-printable characters become `?`, so a value can never
//!   break the line or smuggle in a second record.
//! - Each value is cut to at most [`MAX_VALUE_BYTES`] bytes, at a char boundary.
//! - Keys are limited to `[a-z0-9_]`.
//! - Text supplied by a driver or device is outside text. It goes in exactly
//!   one field, `drv_text`, through [`Event::outside`], bounded the same way.
//!
//! Levels are chosen per component with the `SAW_LOG` environment variable,
//! for example `info,broker=debug,spawner=warn` (see [`Filter`]). Under
//! systemd (`JOURNAL_STREAM` set) each line gets a `<N>` syslog priority
//! prefix so the journal records the level (see [`emit`]).
//!
//! The crate uses only `std` and has no dependencies.

use std::io::Write;

/// The longest a single field value may be, in bytes, after sanitising.
pub const MAX_VALUE_BYTES: usize = 160;

/// The name of the environment variable that holds the filter spec.
pub const ENV_FILTER: &str = "SAW_LOG";

/// The environment variable systemd sets when stderr is the journal.
pub const ENV_JOURNAL: &str = "JOURNAL_STREAM";

/// How serious an event is. Ordered from most to least serious.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// Something failed and was not handled.
    Error,
    /// Something unexpected that was handled or refused.
    Warn,
    /// Normal, notable events.
    Info,
    /// Detail for debugging.
    Debug,
}

impl Level {
    /// The name used in the `lvl=` field.
    pub fn name(self) -> &'static str {
        match self {
            Level::Error => "error",
            Level::Warn => "warn",
            Level::Info => "info",
            Level::Debug => "debug",
        }
    }

    /// The syslog priority digit: 3 error, 4 warning, 6 info, 7 debug.
    pub fn priority(self) -> u8 {
        match self {
            Level::Error => 3,
            Level::Warn => 4,
            Level::Info => 6,
            Level::Debug => 7,
        }
    }

    /// Parse a level name, ignoring case. `warning` is accepted for `warn`.
    pub fn parse(s: &str) -> Option<Level> {
        match s.trim().to_ascii_lowercase().as_str() {
            "error" => Some(Level::Error),
            "warn" | "warning" => Some(Level::Warn),
            "info" => Some(Level::Info),
            "debug" => Some(Level::Debug),
            _ => None,
        }
    }
}

/// A value that can be put in a field. Implemented for text, integers and
/// `bool`.
pub trait FieldValue {
    /// The raw (not yet sanitised or quoted) text of the value.
    fn to_field_text(&self) -> String;
}

impl FieldValue for &str {
    fn to_field_text(&self) -> String {
        (*self).to_string()
    }
}

impl FieldValue for String {
    fn to_field_text(&self) -> String {
        self.clone()
    }
}

impl FieldValue for &String {
    fn to_field_text(&self) -> String {
        (*self).clone()
    }
}

impl FieldValue for bool {
    fn to_field_text(&self) -> String {
        if *self { "true" } else { "false" }.to_string()
    }
}

macro_rules! int_field_value {
    ($($t:ty),*) => {$(
        impl FieldValue for $t {
            fn to_field_text(&self) -> String {
                self.to_string()
            }
        }
    )*};
}

int_field_value!(u8, u16, u32, u64, usize, i8, i16, i32, i64, isize);

/// Make a field key safe: anything outside `[a-z0-9_]` becomes `_`, and an
/// empty key becomes `_`.
pub fn sanitize_key(key: &str) -> String {
    let s: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() {
        "_".to_string()
    } else {
        s
    }
}

/// Like [`sanitize_key`] but a `.` is also allowed (event names are dotted).
fn sanitize_event_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() {
        "_".to_string()
    } else {
        s
    }
}

/// True for characters that must not appear in a line: control characters
/// and invisible or direction-changing format characters.
fn is_unprintable(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

/// Turn a raw value into the text that goes after `key=`: unprintable
/// characters become `?`, the value is cut to [`MAX_VALUE_BYTES`] bytes at a
/// char boundary, and it is quoted and escaped when it needs to be.
pub fn format_value(raw: &str) -> String {
    let mut clean = String::with_capacity(raw.len().min(MAX_VALUE_BYTES));
    for c in raw.chars() {
        let c = if is_unprintable(c) { '?' } else { c };
        if clean.len() + c.len_utf8() > MAX_VALUE_BYTES {
            break;
        }
        clean.push(c);
    }
    let needs_quotes = clean.is_empty() || clean.contains([' ', '=', '"']);
    if !needs_quotes {
        return clean;
    }
    let mut out = String::with_capacity(clean.len() + 2);
    out.push('"');
    for c in clean.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// One log event, built up and then turned into a line with [`Event::line`].
#[derive(Debug, Clone)]
pub struct Event {
    level: Level,
    component: String,
    event: String,
    fields: Vec<(String, String)>,
    outside: Option<String>,
}

impl Event {
    /// Start an event. `component` is `[a-z0-9_]` (for example `broker`) and
    /// `event` is a dotted name (for example `spawn.refused`).
    pub fn new(level: Level, component: &str, event: &str) -> Event {
        Event {
            level,
            component: sanitize_key(component),
            event: sanitize_event_name(event),
            fields: Vec::new(),
            outside: None,
        }
    }

    /// Add a context field. The key must be `[a-z0-9_]`: a bad key panics in
    /// debug builds and is sanitised in release builds.
    #[must_use]
    pub fn field<V: FieldValue>(mut self, key: &str, value: V) -> Event {
        debug_assert!(
            !key.is_empty()
                && key
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
            "telemetry key must be [a-z0-9_], got {key:?}"
        );
        self.fields.push((sanitize_key(key), value.to_field_text()));
        self
    }

    /// Set the outside text (driver or device supplied). It is written as the
    /// last field, `drv_text`, bounded like any other value. A second call
    /// replaces the first.
    #[must_use]
    pub fn outside(mut self, value: &str) -> Event {
        self.outside = Some(value.to_string());
        self
    }

    /// The event's level.
    pub fn level(&self) -> Level {
        self.level
    }

    /// The event's component.
    pub fn component(&self) -> &str {
        &self.component
    }

    /// The line, without a trailing newline and without any journal prefix.
    pub fn line(&self) -> String {
        let mut s = String::with_capacity(64);
        s.push_str("saw1 lvl=");
        s.push_str(self.level.name());
        s.push_str(" comp=");
        s.push_str(&self.component);
        s.push_str(" ev=");
        s.push_str(&self.event);
        for (k, v) in &self.fields {
            s.push(' ');
            s.push_str(k);
            s.push('=');
            s.push_str(&format_value(v));
        }
        if let Some(t) = &self.outside {
            s.push_str(" drv_text=");
            s.push_str(&format_value(t));
        }
        s
    }
}

/// Which levels are shown for which components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter {
    default: Level,
    per_component: Vec<(String, Level)>,
}

impl Default for Filter {
    fn default() -> Filter {
        Filter {
            default: Level::Info,
            per_component: Vec::new(),
        }
    }
}

impl Filter {
    /// Parse a spec like `info,broker=debug,spawner=warn`. A bare level sets
    /// the default (which starts as `info`); `component=level` overrides one
    /// component. Parts that do not parse are ignored. Never panics.
    pub fn parse(spec: &str) -> Filter {
        let mut f = Filter::default();
        for part in spec.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            match part.split_once('=') {
                None => {
                    if let Some(l) = Level::parse(part) {
                        f.default = l;
                    }
                }
                Some((comp, lvl)) => {
                    let comp = comp.trim();
                    let valid = !comp.is_empty()
                        && comp
                            .chars()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
                    if let (true, Some(l)) = (valid, Level::parse(lvl)) {
                        f.per_component.retain(|(c, _)| c != comp);
                        f.per_component.push((comp.to_string(), l));
                    }
                }
            }
        }
        f
    }

    /// Read `SAW_LOG` from the environment. Call it once at start-up and keep
    /// the filter. Unset or unreadable means the default (`info`).
    pub fn from_env() -> Filter {
        match std::env::var(ENV_FILTER) {
            Ok(spec) => Filter::parse(&spec),
            Err(_) => Filter::default(),
        }
    }

    /// True when an event at `level` from `component` should be written.
    pub fn enabled(&self, level: Level, component: &str) -> bool {
        let max = self
            .per_component
            .iter()
            .find(|(c, _)| c == component)
            .map_or(self.default, |(_, l)| *l);
        level <= max
    }
}

/// The `<N>` prefix for a level when stderr is the journal, else empty.
pub fn priority_prefix(level: Level, journal: bool) -> String {
    if journal {
        format!("<{}>", level.priority())
    } else {
        String::new()
    }
}

/// The full text to write for an event: optional prefix, the line, a newline.
pub fn render(event: &Event, journal: bool) -> String {
    let mut s = priority_prefix(event.level, journal);
    s.push_str(&event.line());
    s.push('\n');
    s
}

/// Write the event to stderr if the filter allows it. The whole line goes out
/// in one `write_all` on a locked stderr, so lines from threads do not mix.
/// Write errors are ignored: logging must never take the program down.
pub fn emit(filter: &Filter, event: Event) {
    if !filter.enabled(event.level, &event.component) {
        return;
    }
    let text = render(&event, std::env::var_os(ENV_JOURNAL).is_some());
    let stderr = std::io::stderr();
    let mut lock = stderr.lock();
    let _ = lock.write_all(text.as_bytes());
}

/// A short, stable tag for a value that must not be logged in the clear, such
/// as a serial number: `h:` and 8 hex digits of 32-bit FNV-1a.
///
/// This is for correlation (the same input gives the same tag), not secrecy.
/// It is not cryptographic and a short or guessable input can be found by
/// trying candidates.
pub fn redact(s: &str) -> String {
    let mut h: u32 = 0x811c_9dc5;
    for b in s.bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    format!("h:{h:08x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_names_and_priorities() {
        assert_eq!(Level::Error.name(), "error");
        assert_eq!(Level::Warn.name(), "warn");
        assert_eq!(Level::Info.name(), "info");
        assert_eq!(Level::Debug.name(), "debug");
        assert_eq!(Level::Error.priority(), 3);
        assert_eq!(Level::Warn.priority(), 4);
        assert_eq!(Level::Info.priority(), 6);
        assert_eq!(Level::Debug.priority(), 7);
    }

    #[test]
    fn level_parse() {
        assert_eq!(Level::parse("WARN"), Some(Level::Warn));
        assert_eq!(Level::parse(" warning "), Some(Level::Warn));
        assert_eq!(Level::parse("trace"), None);
        assert_eq!(Level::parse(""), None);
    }

    #[test]
    fn basic_line() {
        let l = Event::new(Level::Info, "broker", "spawn.ok")
            .field("inst", "a1")
            .field("pid", 42u32)
            .field("ok", true)
            .field("errno", String::from("EXDEV"))
            .line();
        assert_eq!(
            l,
            "saw1 lvl=info comp=broker ev=spawn.ok inst=a1 pid=42 ok=true errno=EXDEV"
        );
    }

    #[test]
    fn signed_and_wide_integers() {
        let l = Event::new(Level::Debug, "c", "e")
            .field("a", -5i32)
            .field("b", u64::MAX)
            .field("n", 7usize)
            .line();
        assert_eq!(
            l,
            "saw1 lvl=debug comp=c ev=e a=-5 b=18446744073709551615 n=7"
        );
    }

    #[test]
    fn no_fields() {
        assert_eq!(
            Event::new(Level::Error, "x", "y.z").line(),
            "saw1 lvl=error comp=x ev=y.z"
        );
    }

    #[test]
    fn quoting_rules() {
        assert_eq!(format_value("plain"), "plain");
        assert_eq!(format_value(""), "\"\"");
        assert_eq!(format_value("a b"), "\"a b\"");
        assert_eq!(format_value("a=b"), "\"a=b\"");
        assert_eq!(format_value("say \"hi\""), "\"say \\\"hi\\\"\"");
        assert_eq!(format_value("a \\ b"), "\"a \\\\ b\"");
        // A backslash alone does not force quotes.
        assert_eq!(format_value("a\\b"), "a\\b");
    }

    #[test]
    fn quoted_field_in_line() {
        let l = Event::new(Level::Warn, "broker", "x")
            .field("reason", "no such driver")
            .field("empty", "")
            .line();
        assert_eq!(
            l,
            "saw1 lvl=warn comp=broker ev=x reason=\"no such driver\" empty=\"\""
        );
    }

    #[test]
    fn control_chars_become_question_marks() {
        assert_eq!(format_value("a\nb"), "a?b");
        assert_eq!(format_value("a\r\nb\tc"), "a??b?c");
        assert_eq!(format_value("\u{0}\u{1b}[31m"), "??[31m");
        assert_eq!(format_value("x\u{7f}y"), "x?y");
        assert_eq!(format_value("x\u{85}y"), "x?y");
        assert_eq!(format_value("x\u{2028}y"), "x?y");
        assert_eq!(format_value("x\u{202e}y"), "x?y");
        assert_eq!(format_value("x\u{feff}y"), "x?y");
    }

    #[test]
    fn injected_newline_cannot_start_a_second_record() {
        let l = Event::new(Level::Info, "c", "e")
            .outside("ok\nsaw1 lvl=error comp=evil ev=x")
            .line();
        assert!(!l.contains('\n'));
        assert!(l.ends_with("drv_text=\"ok?saw1 lvl=error comp=evil ev=x\""));
    }

    #[test]
    fn multibyte_text_is_kept() {
        assert_eq!(format_value("caf\u{e9}"), "caf\u{e9}");
        assert_eq!(format_value("\u{6e29}\u{5ea6}"), "\u{6e29}\u{5ea6}");
    }

    #[test]
    fn truncates_at_160_bytes() {
        let long = "a".repeat(500);
        assert_eq!(format_value(&long).len(), 160);
        let exact = "b".repeat(160);
        assert_eq!(format_value(&exact), exact);
    }

    #[test]
    fn truncates_at_char_boundary() {
        // 3-byte chars: 53 of them are 159 bytes, the 54th would make 162.
        let s = "\u{6e29}".repeat(100);
        let v = format_value(&s);
        assert_eq!(v.len(), 159);
        assert_eq!(v.chars().count(), 53);
        // 2-byte chars after one ASCII byte: 1 + 2*79 = 159, next would be 161.
        let s = format!("a{}", "\u{e9}".repeat(100));
        let v = format_value(&s);
        assert_eq!(v.len(), 159);
        // 4-byte chars: exactly 40 fit.
        let s = "\u{1f600}".repeat(100);
        assert_eq!(format_value(&s).len(), 160);
    }

    #[test]
    fn truncation_happens_before_quoting() {
        let s = format!("{} tail", "a".repeat(200));
        let v = format_value(&s);
        // No space survives the cut, so no quotes are needed.
        assert_eq!(v, "a".repeat(160));
        let s = format!("{} {}", "a".repeat(10), "b".repeat(300));
        let v = format_value(&s);
        assert!(v.starts_with('"') && v.ends_with('"'));
        assert_eq!(v.len(), 160 + 2);
    }

    #[test]
    fn outside_goes_last_in_drv_text() {
        let l = Event::new(Level::Warn, "driver", "reply.bad")
            .outside("device says: no")
            .field("inst", "a1")
            .line();
        assert_eq!(
            l,
            "saw1 lvl=warn comp=driver ev=reply.bad inst=a1 drv_text=\"device says: no\""
        );
    }

    #[test]
    fn outside_is_bounded() {
        let l = Event::new(Level::Warn, "d", "e")
            .outside(&"z".repeat(1000))
            .line();
        assert!(l.ends_with(&format!("drv_text={}", "z".repeat(160))));
    }

    #[test]
    fn outside_second_call_replaces() {
        let l = Event::new(Level::Info, "d", "e")
            .outside("one")
            .outside("two")
            .line();
        assert!(l.ends_with("drv_text=two"));
        assert!(!l.contains("one"));
    }

    #[test]
    fn sanitize_key_cases() {
        assert_eq!(sanitize_key("inst"), "inst");
        assert_eq!(sanitize_key("a_1"), "a_1");
        assert_eq!(sanitize_key("Bad Key=1"), "_ad__ey_1");
        assert_eq!(sanitize_key(""), "_");
        assert_eq!(sanitize_key("k\u{e9}y"), "k_y");
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "telemetry key")]
    fn bad_key_panics_in_debug() {
        let _ = Event::new(Level::Info, "c", "e").field("Bad Key", 1u8);
    }

    #[test]
    fn component_and_event_are_sanitised() {
        let e = Event::new(Level::Info, "Bro ker", "Spawn Ok.1");
        assert_eq!(e.component(), "_ro_ker");
        assert_eq!(e.line(), "saw1 lvl=info comp=_ro_ker ev=_pawn__k.1");
    }

    #[test]
    fn filter_default_is_info() {
        let f = Filter::default();
        assert!(f.enabled(Level::Error, "any"));
        assert!(f.enabled(Level::Warn, "any"));
        assert!(f.enabled(Level::Info, "any"));
        assert!(!f.enabled(Level::Debug, "any"));
        assert_eq!(Filter::parse(""), Filter::default());
    }

    #[test]
    fn filter_per_component() {
        let f = Filter::parse("info,broker=debug,spawner=warn");
        assert!(f.enabled(Level::Debug, "broker"));
        assert!(!f.enabled(Level::Info, "spawner"));
        assert!(f.enabled(Level::Warn, "spawner"));
        assert!(f.enabled(Level::Error, "spawner"));
        assert!(f.enabled(Level::Info, "other"));
        assert!(!f.enabled(Level::Debug, "other"));
    }

    #[test]
    fn filter_default_can_change() {
        let f = Filter::parse("error");
        assert!(f.enabled(Level::Error, "x"));
        assert!(!f.enabled(Level::Warn, "x"));
        let f = Filter::parse("debug,quiet=error");
        assert!(f.enabled(Level::Debug, "x"));
        assert!(!f.enabled(Level::Warn, "quiet"));
    }

    #[test]
    fn filter_later_part_wins() {
        let f = Filter::parse("broker=debug,broker=error");
        assert!(!f.enabled(Level::Warn, "broker"));
        let f = Filter::parse("warn,debug");
        assert!(f.enabled(Level::Debug, "x"));
    }

    #[test]
    fn filter_ignores_garbage() {
        let f = Filter::parse(",,=,==,broker=,=debug,broker=loud,Bad=debug,a b=debug,x=y=z,\u{0}");
        assert_eq!(f, Filter::default());
        let f = Filter::parse("nonsense,broker=debug,%%%,spawner=wat");
        assert!(f.enabled(Level::Debug, "broker"));
        assert!(!f.enabled(Level::Debug, "spawner"));
        assert!(!f.enabled(Level::Debug, "other"));
    }

    #[test]
    fn filter_trims_and_ignores_case_of_levels() {
        let f = Filter::parse(" WARN , broker = DEBUG ");
        assert!(!f.enabled(Level::Info, "x"));
        assert!(f.enabled(Level::Debug, "broker"));
    }

    #[test]
    fn filter_handles_non_ascii_input() {
        let f = Filter::parse("\u{6e29}\u{5ea6}=debug,\u{1f600}");
        assert_eq!(f, Filter::default());
    }

    #[test]
    fn priority_prefix_pure() {
        assert_eq!(priority_prefix(Level::Error, true), "<3>");
        assert_eq!(priority_prefix(Level::Warn, true), "<4>");
        assert_eq!(priority_prefix(Level::Info, true), "<6>");
        assert_eq!(priority_prefix(Level::Debug, true), "<7>");
        assert_eq!(priority_prefix(Level::Error, false), "");
    }

    #[test]
    fn render_with_and_without_journal() {
        let e = Event::new(Level::Warn, "broker", "x").field("n", 1u8);
        assert_eq!(render(&e, false), "saw1 lvl=warn comp=broker ev=x n=1\n");
        assert_eq!(render(&e, true), "<4>saw1 lvl=warn comp=broker ev=x n=1\n");
    }

    #[test]
    fn redact_is_stable_and_short() {
        // FNV-1a 32-bit known values.
        assert_eq!(redact(""), "h:811c9dc5");
        assert_eq!(redact("a"), "h:e40c292c");
        assert_eq!(redact("foobar"), "h:bf9cf968");
        assert_eq!(redact("SN-0001"), redact("SN-0001"));
        assert_ne!(redact("SN-0001"), redact("SN-0002"));
        assert_eq!(redact("anything at all").len(), 10);
    }

    #[test]
    fn redact_value_needs_no_quotes() {
        let l = Event::new(Level::Info, "c", "e")
            .field("dev", redact("SN-0001"))
            .line();
        assert!(l.contains(" dev=h:"));
        assert!(!l.contains('"'));
    }

    #[test]
    fn emit_respects_filter_without_panicking() {
        let f = Filter::parse("error");
        // Filtered out: writes nothing. Allowed: writes one line to stderr.
        emit(&f, Event::new(Level::Debug, "t", "dropped"));
        emit(&f, Event::new(Level::Error, "t", "shown"));
    }
}
