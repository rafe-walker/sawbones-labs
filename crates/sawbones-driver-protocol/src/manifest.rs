//! The driver manifest (contract section 4): the agent-readable datasheet,
//! admitted with the driver and hashed with it. Names follow
//! `[a-z0-9_.]{1,32}` and versions `[0-9a-z.+-]{1,32}`; everything else is
//! outside text.
//!
//! The write list holds fixed commands with typed slots. The daemon builds
//! the bytes of a frame itself ([`WriteDecl::render`]); a driver names a
//! frame and gives slot values, never bytes.

use sawbones_instrument::ConfigEffect;
use sawbones_reading::{DecimalValue, Ident, Unit};
use serde::{Deserialize, Serialize};

use crate::message::{LinkKind, Version};

/// The manifest schema version this crate reads.
pub const MANIFEST_SCHEMA: u32 = 1;

/// Largest manifest the daemon admits, in bytes. It travels inside one
/// frame as a JSON string, so it stays well under the frame limit.
pub const MAX_MANIFEST_BYTES: usize = 24 * 1024;

/// The line ending the daemon adds to every frame it writes.
pub const LINE_ENDING: &[u8] = b"\n";

/// Whether `s` matches `[a-z0-9_.]{1,32}`.
pub fn valid_name(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'.')
}

/// Whether `s` matches `[0-9a-z.+-]{1,32}`.
pub fn valid_version(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'+' | b'-')
        })
}

/// Why a manifest was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
    /// Over [`MAX_MANIFEST_BYTES`].
    #[error("manifest is over {MAX_MANIFEST_BYTES} bytes")]
    TooLarge,
    /// Not valid JSON for the manifest type (including an unknown field).
    #[error("manifest is not valid: {0}")]
    Json(String),
    /// A rule of the contract is broken.
    #[error("manifest breaks a rule: {0}")]
    Rule(String),
}

fn rule<T>(msg: impl Into<String>) -> Result<T, ManifestError> {
    Err(ManifestError::Rule(msg.into()))
}

/// Who wrote the driver and which protocol it speaks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriverInfo {
    /// `vendor.family`, matching [`valid_name`].
    pub name: String,
    /// Matching [`valid_version`].
    pub version: String,
    /// Oldest protocol version it speaks.
    pub protocol_min: Version,
    /// Newest protocol version it speaks.
    pub protocol_max: Version,
    /// Licence, as outside text.
    pub license: String,
    /// Source repository, as outside text.
    pub source_repository: String,
    /// Source commit, as outside text.
    pub source_commit: String,
}

/// A model the driver serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Family {
    /// The model, as outside text.
    pub model: String,
    /// How `probe` tells it from others, as outside text.
    pub probe: String,
}

/// A channel the driver may report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelDecl {
    /// The channel name: the part of an observation's `source_id` after the
    /// instrument id and a `/`. Matches [`valid_name`].
    pub name: String,
    /// The quantity, from the shared vocabulary.
    pub quantity: Ident,
    /// The unit, or absent for a channel that has none (a flag, a level, a
    /// count). An observation on the channel must then have no unit either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<Unit>,
    /// Lowest value the channel may report, as plain decimal text.
    pub min: Option<String>,
    /// Highest value the channel may report, as plain decimal text.
    pub max: Option<String>,
    /// Resolution, as outside text.
    pub resolution: Option<String>,
    /// Accuracy, as outside text.
    pub accuracy: Option<String>,
    /// Further quantities this channel may report, for a channel whose
    /// quantity follows the instrument's own function (a multimeter's main
    /// display shows volts, ohms or farads depending on the dial). Empty for
    /// a channel with the one quantity above.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alternatives: Vec<ChannelAlt>,
}

/// One more quantity a channel may report (see [`ChannelDecl::alternatives`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelAlt {
    /// The quantity, from the shared vocabulary.
    pub quantity: Ident,
    /// The unit, or `None` for a reading the instrument gives no unit for
    /// (a temperature the operator has not named a unit for).
    pub unit: Option<Unit>,
    /// Lowest value, as plain decimal text.
    pub min: Option<String>,
    /// Highest value, as plain decimal text.
    pub max: Option<String>,
}

fn bound_f64(text: &Option<String>) -> Option<f64> {
    text.as_deref()
        .and_then(|t| DecimalValue::parse(t).ok())
        .map(|v| v.as_f64())
}

impl ChannelDecl {
    /// Whether a reading with this quantity, unit and value is one the
    /// channel may report: the channel's own quantity and unit, or one of its
    /// alternatives, with the value inside that entry's bounds.
    pub fn accepts(&self, quantity: &Ident, unit: Option<&Unit>, value: f64) -> bool {
        let within = |min: Option<f64>, max: Option<f64>| {
            !min.is_some_and(|m| value < m) && !max.is_some_and(|m| value > m)
        };
        if *quantity == self.quantity
            && unit == self.unit.as_ref()
            && within(self.min_f64(), self.max_f64())
        {
            return true;
        }
        self.alternatives.iter().any(|a| {
            a.quantity == *quantity
                && a.unit.as_ref() == unit
                && within(bound_f64(&a.min), bound_f64(&a.max))
        })
    }

    /// The lowest value as a number, if the manifest gives one.
    pub fn min_f64(&self) -> Option<f64> {
        self.min
            .as_deref()
            .and_then(|t| DecimalValue::parse(t).ok())
            .map(|v| v.as_f64())
    }

    /// The highest value as a number, if the manifest gives one.
    pub fn max_f64(&self) -> Option<f64> {
        self.max
            .as_deref()
            .and_then(|t| DecimalValue::parse(t).ok())
            .map(|v| v.as_f64())
    }
}

/// One value a setting accepts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingValue {
    /// The value: 1 to 32 bytes of `A-Z a-z 0-9 _ . -` (a range keeps its
    /// own spelling, such as `50mV`).
    pub value: String,
    /// What it does beyond the instrument. The daemon takes the class from
    /// here, never from the driver's answer.
    pub effect: ConfigEffect,
}

/// A setting changed through `invoke`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingDecl {
    /// The setting, matching [`valid_name`].
    pub name: String,
    /// The values it accepts.
    pub values: Vec<SettingValue>,
}

/// A typed slot in a write frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Slot {
    /// One word from a fixed list.
    Word {
        /// The slot's name, matching [`valid_name`], used as `{name}` in the
        /// template.
        name: String,
        /// The words, each 1 to 32 bytes of `A-Z a-z 0-9 _ . -`.
        values: Vec<String>,
    },
    /// A bounded integer.
    Int {
        /// The slot's name.
        name: String,
        /// Lowest value.
        min: i64,
        /// Highest value.
        max: i64,
    },
    /// Exactly `digits` lower-case hexadecimal digits (the `0011` of a
    /// BlueZ `char0011` object name).
    Hex {
        /// The slot's name.
        name: String,
        /// How many digits, 1 to 8.
        digits: u8,
    },
}

/// One frame the driver may ask the daemon to write on a serial link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteDecl {
    /// The frame's name, matching [`valid_name`].
    pub name: String,
    /// The fixed command, printable ASCII with `{slot}` placeholders and no
    /// `;`. The daemon adds the line ending.
    pub template: String,
    /// The typed slots, each used once in the template.
    pub slots: Vec<Slot>,
    /// The effect class the driver claims. It can raise the class the
    /// daemon's safety table gives and never lower it.
    pub effect: ConfigEffect,
    /// The setting this frame implements, if any.
    pub setting: Option<String>,
}

/// Most command lines a manifest may declare.
pub const MAX_COMMANDS: usize = 16;

/// Longest deadline a command may declare, in milliseconds.
pub const COMMAND_DEADLINE_MAX_MS: u32 = 60_000;

/// What a command line does, as the driver claims it. The daemon's safety
/// table for the family can only raise it, never lower it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandEffect {
    /// Reads and changes nothing, on the instrument or on the host.
    Query,
    /// Opens or keeps the daemon's link to the one configured device (a
    /// Bluetooth connection) and changes nothing on the device. Allowed
    /// outside an `invoke`, only where the family's table lists it.
    Link,
    /// Changes something (a D-Bus `WriteValue` or `Set`). Treated as a write:
    /// it must belong to a running `invoke` and pass the family's table.
    Change,
}

/// One command line the driver may ask the daemon to run on a `command`
/// link. The daemon builds the argument vector itself from the fixed words
/// and the typed values, runs the program it holds the path of (the driver
/// never names a path), with no shell, an empty environment and the limits
/// below. A driver names the command and gives one value per slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandDecl {
    /// The command's name, matching [`valid_name`].
    pub name: String,
    /// The program, by name (`busctl`, `ethtool`), matching [`valid_name`].
    /// The daemon's link says which executable that is.
    pub program: String,
    /// The argument vector, one entry per argument: printable ASCII, no `;`,
    /// with `{slot}` placeholders for the typed slots and `{fixed}`
    /// placeholders for values the daemon holds (listed in `fixed`).
    pub argv: Vec<String>,
    /// The typed slots, each used once in `argv`, in order.
    pub slots: Vec<Slot>,
    /// Names of values the daemon's link supplies (an object path, an
    /// interface name), used in `argv` as `{name}`. The driver cannot change
    /// them.
    #[serde(default)]
    pub fixed: Vec<String>,
    /// The effect class the driver claims.
    pub effect: CommandEffect,
    /// Most bytes of standard output kept, 1 to
    /// [`crate::message::COMMAND_STDOUT_MAX`]. The process is killed past it.
    pub max_stdout_bytes: u32,
    /// Wall-clock deadline in milliseconds, 100 to
    /// [`COMMAND_DEADLINE_MAX_MS`]. The process is killed past it.
    pub deadline_ms: u32,
}

impl CommandDecl {
    fn arg_parts(&self) -> Result<Vec<Vec<Part>>, String> {
        let mut all = Vec::with_capacity(self.argv.len());
        let mut slot_names = Vec::new();
        let mut fixed_used = Vec::new();
        for arg in &self.argv {
            let parts = split_template(arg)?;
            for p in &parts {
                if let Part::Slot(n) = p {
                    if self.slots.iter().any(|s| s.name() == n) {
                        slot_names.push(n.clone());
                    } else if self.fixed.iter().any(|f| f == n) {
                        fixed_used.push(n.clone());
                    } else {
                        return Err(format!("placeholder {n} is neither a slot nor fixed"));
                    }
                }
            }
            all.push(parts);
        }
        let declared: Vec<String> = self.slots.iter().map(|s| s.name().to_owned()).collect();
        if slot_names != declared {
            return Err("slots are not the argv placeholders, in order, once each".into());
        }
        if !self.fixed.iter().all(|f| fixed_used.contains(f)) {
            return Err("a fixed name is not used in argv".into());
        }
        Ok(all)
    }

    fn validate(&self) -> Result<(), ManifestError> {
        if !valid_name(&self.name) || !valid_name(&self.program) {
            return rule("command name or program is not [a-z0-9_.]{1,32}");
        }
        if self.argv.is_empty() || self.argv.len() > 24 {
            return rule("command argv must hold 1 to 24 entries");
        }
        if let Err(e) = self.arg_parts() {
            return rule(format!("command {} has a bad argv: {e}", self.name));
        }
        check_slots(&self.slots)?;
        unique(self.fixed.iter().map(String::as_str), "fixed name")?;
        if !self.fixed.iter().all(|f| valid_name(f))
            || self
                .fixed
                .iter()
                .any(|f| self.slots.iter().any(|s| s.name() == f))
        {
            return rule("command fixed names are not [a-z0-9_.]{1,32} or repeat a slot name");
        }
        if self.max_stdout_bytes == 0
            || self.max_stdout_bytes as usize > crate::message::COMMAND_STDOUT_MAX
        {
            return rule("command max_stdout_bytes is out of range");
        }
        if !(100..=COMMAND_DEADLINE_MAX_MS).contains(&self.deadline_ms) {
            return rule("command deadline_ms is out of range");
        }
        Ok(())
    }

    /// The argument vector for `args` (one value per slot) and the link's
    /// `fixed` values. Refuses a value a slot does not accept, a missing or
    /// unexpected count, a fixed name the link does not supply, and any
    /// result that is empty, outside printable ASCII or holds `;`.
    ///
    /// # Errors
    ///
    /// Why it was refused, in the daemon's words.
    pub fn render(
        &self,
        args: &[String],
        fixed: &std::collections::BTreeMap<String, String>,
    ) -> Result<Vec<String>, String> {
        let parts = self.arg_parts()?;
        if args.len() != self.slots.len() {
            return Err(format!(
                "command {} takes {} values, got {}",
                self.name,
                self.slots.len(),
                args.len()
            ));
        }
        let mut next = 0;
        let mut out = Vec::with_capacity(parts.len());
        for arg in &parts {
            let mut text = String::new();
            for part in arg {
                match part {
                    Part::Lit(l) => text.push_str(l),
                    Part::Slot(n) if self.fixed.iter().any(|f| f == n) => {
                        let value = fixed
                            .get(n)
                            .ok_or_else(|| format!("the link supplies no value for {n}"))?;
                        text.push_str(value);
                    }
                    Part::Slot(_) => {
                        let slot = &self.slots[next];
                        let value = &args[next];
                        if !slot.accepts(value) {
                            return Err(format!("value for slot {} is not accepted", slot.name()));
                        }
                        text.push_str(value);
                        next += 1;
                    }
                }
            }
            if text.is_empty() || !printable(&text) || text.contains(';') {
                return Err("argument is empty, not plain printable ASCII, or holds ';'".into());
            }
            out.push(text);
        }
        Ok(out)
    }
}

/// One symptom, written for an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailureMode {
    /// What is seen.
    pub symptom: String,
    /// The likely cause.
    pub cause: String,
    /// What to check.
    pub check: String,
}

/// A closed statement of what kind of instrument a driver serves, so the
/// daemon can key a behaviour on the manifest instead of a configured kind.
///
/// A capability is a label and, for two of them, the names of channels the
/// manifest already declares. It carries no write permission: it never adds
/// a frame, a command, a setting or an effect class, and never widens what
/// the family's safety table allows. Only a name from this list parses; an
/// unknown capability or field is a parse error, so a manifest that asks for
/// something this daemon does not know is refused, not ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Capability {
    /// A listen-only counter or capture tap: kept out of conditions, pairs
    /// and waits.
    Capture {},
    /// A presence-radar style instrument whose silence and noise are
    /// reported as such, not as a driver fault.
    ListenQuiet {},
    /// The instrument reports a function dial (a meter's measuring function).
    Dial {},
    /// Energy can be integrated from a voltage and a current channel.
    Energy {
        /// The declared channel holding the bus voltage.
        voltage_channel: String,
        /// The declared channel holding the bus current.
        current_channel: String,
    },
    /// A soldering-iron joint can be watched from three declared channels.
    Joint {
        /// The tip temperature channel.
        tip: String,
        /// The setpoint temperature channel.
        setpoint: String,
        /// The heater power channel.
        heater: String,
    },
}

impl Capability {
    /// The capability's name as written in a manifest.
    pub const fn name(&self) -> &'static str {
        match self {
            Capability::Capture {} => "capture",
            Capability::ListenQuiet {} => "listen_quiet",
            Capability::Dial {} => "dial",
            Capability::Energy { .. } => "energy",
            Capability::Joint { .. } => "joint",
        }
    }

    /// The channel names this capability points at.
    fn channels(&self) -> Vec<&str> {
        match self {
            Capability::Capture {} | Capability::ListenQuiet {} | Capability::Dial {} => Vec::new(),
            Capability::Energy {
                voltage_channel,
                current_channel,
            } => vec![voltage_channel, current_channel],
            Capability::Joint {
                tip,
                setpoint,
                heater,
            } => vec![tip, setpoint, heater],
        }
    }
}

/// The manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Schema version, [`MANIFEST_SCHEMA`].
    pub schema: u32,
    /// The driver.
    pub driver: DriverInfo,
    /// The models it serves.
    pub families: Vec<Family>,
    /// The link kinds it needs.
    pub links: Vec<LinkKind>,
    /// The channels it may report.
    pub channels: Vec<ChannelDecl>,
    /// The settings it accepts.
    pub settings: Vec<SettingDecl>,
    /// The frames it may ask to write.
    #[serde(default)]
    pub writes: Vec<WriteDecl>,
    /// Sysfs attribute names it may ask for.
    #[serde(default)]
    pub sysfs: Vec<String>,
    /// Command lines it may ask for on a `command` link.
    #[serde(default)]
    pub commands: Vec<CommandDecl>,
    /// Symptoms and checks, for an agent.
    #[serde(default)]
    pub failure_modes: Vec<FailureMode>,
    /// What kind of instrument this is, from the closed [`Capability`] list.
    /// Absent in a manifest written before the field existed, and then left
    /// out again on serialising, so such a manifest keeps its bytes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<Capability>,
    /// The name of the write-safety table for this driver's family. The
    /// tables are built into the daemon from reviewed files; the name only
    /// picks one. Absent, or a name the daemon does not know, means no writes
    /// and no commands at all. Left out again on serialising when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safety: Option<String>,
}

/// A piece of a write template.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    Lit(String),
    Slot(String),
}

/// Most attribute names a manifest may list for a `sysfs` link.
pub const MAX_SYSFS_ATTRIBUTES: usize = 256;

/// Whether `name` is a plain attribute file name: 1 to 64 bytes of
/// `A-Z a-z 0-9 _ . : -`, not `.` or `..`, no separator. What a `sysfs`
/// manifest entry may be, and what the daemon accepts in a `read_sysfs`
/// call before it looks at any path.
pub fn valid_sysfs_attribute(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

/// Most components in a relative `sysfs` path.
pub const MAX_SYSFS_PATH_COMPONENTS: usize = 6;

/// Whether `name` is a relative path of plain attribute names, joined by `/`:
/// 1 to 96 bytes, at most [`MAX_SYSFS_PATH_COMPONENTS`] components, each one
/// [`valid_sysfs_attribute`] (so no `.`, no `..`, no empty component, no
/// leading or trailing `/`). What a manifest may list for a driver that reads
/// a tree (the brain reads `class/thermal/thermal_zone0/temp` under `/sys`).
/// Whether a link accepts a path at all is the link's decision: a link to one
/// device directory takes plain names only.
pub fn valid_sysfs_path(name: &str) -> bool {
    (1..=96).contains(&name.len())
        && name.split('/').count() <= MAX_SYSFS_PATH_COMPONENTS
        && name.split('/').all(valid_sysfs_attribute)
}

fn printable(s: &str) -> bool {
    s.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

fn word_ok(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn split_template(t: &str) -> Result<Vec<Part>, String> {
    if t.is_empty() || t.len() > 128 {
        return Err("template is empty or over 128 bytes".into());
    }
    if !printable(t) || t.contains(';') {
        return Err("template has a character outside printable ASCII, or ';'".into());
    }
    let mut parts = Vec::new();
    let mut lit = String::new();
    let chars = t.chars();
    let mut chars = chars.peekable();
    while let Some(c) = chars.next() {
        match c {
            // `{{` and `}}` are a literal brace (a D-Bus signature `a{sv}`).
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                lit.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                lit.push('}');
            }
            '{' => {
                let mut name = String::new();
                loop {
                    match chars.next() {
                        Some('}') => break,
                        Some('{') | None => return Err("unbalanced '{' in template".into()),
                        Some(ch) => name.push(ch),
                    }
                }
                if !lit.is_empty() {
                    parts.push(Part::Lit(std::mem::take(&mut lit)));
                }
                parts.push(Part::Slot(name));
            }
            '}' => return Err("unbalanced '}' in template".into()),
            ch => lit.push(ch),
        }
    }
    if !lit.is_empty() {
        parts.push(Part::Lit(lit));
    }
    // Two slots with nothing between them cannot be told apart again.
    if parts
        .windows(2)
        .any(|w| matches!((&w[0], &w[1]), (Part::Slot(_), Part::Slot(_))))
    {
        return Err("two slots are next to each other".into());
    }
    Ok(parts)
}

impl Slot {
    /// The slot's name.
    pub fn name(&self) -> &str {
        match self {
            Slot::Word { name, .. } | Slot::Int { name, .. } | Slot::Hex { name, .. } => name,
        }
    }

    fn accepts(&self, value: &str) -> bool {
        match self {
            Slot::Word { values, .. } => word_ok(value) && values.iter().any(|v| v == value),
            Slot::Hex { digits, .. } => {
                value.len() == usize::from(*digits)
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            }
            Slot::Int { min, max, .. } => {
                // Plain decimal digits only: one spelling per number.
                let digits = value.strip_prefix('-').unwrap_or(value);
                !digits.is_empty()
                    && digits.len() <= 19
                    && digits.bytes().all(|b| b.is_ascii_digit())
                    && (digits == "0" || !digits.starts_with('0'))
                    && value != "-0"
                    && value
                        .parse::<i64>()
                        .is_ok_and(|n| (*min..=*max).contains(&n))
            }
        }
    }
}

impl WriteDecl {
    fn parts(&self) -> Result<Vec<Part>, String> {
        let parts = split_template(&self.template)?;
        let used: Vec<&str> = parts
            .iter()
            .filter_map(|p| match p {
                Part::Slot(n) => Some(n.as_str()),
                Part::Lit(_) => None,
            })
            .collect();
        let declared: Vec<&str> = self.slots.iter().map(Slot::name).collect();
        if used != declared {
            return Err("slots are not the template's placeholders, in order, once each".into());
        }
        Ok(parts)
    }

    /// Builds the bytes to write: the fixed command with the slot values and
    /// the line ending. Refuses a value the slot does not accept, a count
    /// that is not one value per slot, and (as a last line of defence) any
    /// result outside printable ASCII or containing `;`.
    pub fn render(&self, args: &[String]) -> Result<Vec<u8>, String> {
        let parts = self.parts()?;
        if args.len() != self.slots.len() {
            return Err(format!(
                "frame {} takes {} values, got {}",
                self.name,
                self.slots.len(),
                args.len()
            ));
        }
        let mut out = String::new();
        let mut next = 0;
        for part in &parts {
            match part {
                Part::Lit(l) => out.push_str(l),
                Part::Slot(_) => {
                    let slot = &self.slots[next];
                    let value = &args[next];
                    if !slot.accepts(value) {
                        return Err(format!("value for slot {} is not accepted", slot.name()));
                    }
                    out.push_str(value);
                    next += 1;
                }
            }
        }
        if !printable(&out) || out.contains(';') {
            return Err("frame is not plain printable ASCII".into());
        }
        let mut bytes = out.into_bytes();
        bytes.extend_from_slice(LINE_ENDING);
        Ok(bytes)
    }

    /// The slot values that make `bytes` (with or without its line ending),
    /// if this frame can produce them. The inverse of [`WriteDecl::render`],
    /// for a driver whose reader writes raw bytes.
    pub fn parse(&self, bytes: &[u8]) -> Option<Vec<String>> {
        let parts = self.parts().ok()?;
        let text = std::str::from_utf8(bytes).ok()?;
        let text = text
            .strip_suffix("\r\n")
            .or_else(|| text.strip_suffix('\n'))
            .unwrap_or(text);
        let mut rest = text;
        let mut args = Vec::new();
        for part in &parts {
            match part {
                Part::Lit(l) => rest = rest.strip_prefix(l.as_str())?,
                Part::Slot(_) => {
                    let slot = &self.slots[args.len()];
                    let value = match slot {
                        Slot::Word { values, .. } => values
                            .iter()
                            .filter(|v| rest.starts_with(v.as_str()))
                            .max_by_key(|v| v.len())?
                            .clone(),
                        Slot::Hex { digits, .. } => rest.get(..usize::from(*digits))?.to_owned(),
                        Slot::Int { .. } => {
                            let n = rest
                                .char_indices()
                                .take_while(|(i, c)| c.is_ascii_digit() || (*i == 0 && *c == '-'))
                                .count();
                            rest[..n].to_owned()
                        }
                    };
                    rest = &rest[value.len()..];
                    args.push(value);
                }
            }
        }
        if !rest.is_empty() {
            return None;
        }
        // Only an exact reproduction counts.
        (self.render(&args).ok()? == [text.as_bytes(), LINE_ENDING].concat()).then_some(args)
    }
}

impl Manifest {
    /// Parses and checks a manifest from the exact bytes that were hashed.
    pub fn parse(bytes: &[u8]) -> Result<Manifest, ManifestError> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(ManifestError::TooLarge);
        }
        let text = std::str::from_utf8(bytes).map_err(|e| ManifestError::Json(e.to_string()))?;
        let m: Manifest =
            serde_json::from_str(text).map_err(|e| ManifestError::Json(e.to_string()))?;
        m.validate()?;
        Ok(m)
    }

    /// Checks the rules: schema, name and version patterns, unique names,
    /// write templates and slots, bounded text.
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.schema != MANIFEST_SCHEMA {
            return rule(format!("schema {} is not {MANIFEST_SCHEMA}", self.schema));
        }
        let d = &self.driver;
        if !valid_name(&d.name) {
            return rule("driver name is not [a-z0-9_.]{1,32}");
        }
        if !valid_version(&d.version) {
            return rule("driver version is not [0-9a-z.+-]{1,32}");
        }
        if d.protocol_min > d.protocol_max {
            return rule("protocol_min is above protocol_max");
        }
        for text in [&d.license, &d.source_repository, &d.source_commit] {
            if text.len() > 256 {
                return rule("driver info text is over 256 bytes");
            }
        }
        if self.families.is_empty() || self.families.len() > 32 {
            return rule("families must hold 1 to 32 entries");
        }
        for f in &self.families {
            if f.model.len() > 128 || f.probe.len() > 256 {
                return rule("family text is too long");
            }
        }
        unique(self.channels.iter().map(|c| c.name.as_str()), "channel")?;
        for c in &self.channels {
            if !valid_name(&c.name) {
                return rule("channel name is not [a-z0-9_.]{1,32}");
            }
            for bound in [&c.min, &c.max].into_iter().flatten() {
                if DecimalValue::parse(bound).is_err() {
                    return rule("channel range bound is not a plain decimal number");
                }
            }
            if c.alternatives.len() > 16 {
                return rule("channel has more than 16 alternatives");
            }
            for bound in c
                .alternatives
                .iter()
                .flat_map(|a| [&a.min, &a.max])
                .flatten()
            {
                if DecimalValue::parse(bound).is_err() {
                    return rule("channel alternative bound is not a plain decimal number");
                }
            }
            if c.resolution.as_deref().is_some_and(|t| t.len() > 128)
                || c.accuracy.as_deref().is_some_and(|t| t.len() > 128)
            {
                return rule("channel text is too long");
            }
        }
        unique(self.settings.iter().map(|s| s.name.as_str()), "setting")?;
        for s in &self.settings {
            if !valid_name(&s.name) {
                return rule("setting name is not [a-z0-9_.]{1,32}");
            }
            unique(s.values.iter().map(|v| v.value.as_str()), "setting value")?;
            // Values may keep a range's own spelling (`50mV`, `5kOhm`): the
            // same plain words a word slot takes, not the lower-case name
            // pattern.
            if s.values.iter().any(|v| !word_ok(&v.value)) {
                return rule("setting value is not 1 to 32 bytes of A-Z a-z 0-9 _ . -");
            }
        }
        unique(self.writes.iter().map(|w| w.name.as_str()), "write frame")?;
        for w in &self.writes {
            if !valid_name(&w.name) {
                return rule("write frame name is not [a-z0-9_.]{1,32}");
            }
            if w.parts().is_err() {
                return rule(format!(
                    "write frame {} has a bad template or slots",
                    w.name
                ));
            }
            check_slots(&w.slots)?;
            if let Some(setting) = &w.setting {
                if !self.settings.iter().any(|s| &s.name == setting) {
                    return rule("write frame names a setting that is not declared");
                }
            }
        }
        for t in &self.sysfs {
            if t.is_empty() || t.len() > 128 || !printable(t) {
                return rule("sysfs entry is empty, long or not printable ASCII");
            }
        }
        if self.commands.len() > MAX_COMMANDS {
            return rule("too many command lines");
        }
        unique(self.commands.iter().map(|c| c.name.as_str()), "command")?;
        for c in &self.commands {
            c.validate()?;
        }
        // A sysfs entry is a relative path of plain names (usually one): no
        // `..`, no absolute name, no empty part, so a manifest that lists
        // anything else is not admitted at all.
        if self.sysfs.len() > MAX_SYSFS_ATTRIBUTES {
            return rule("sysfs list is too long");
        }
        unique(self.sysfs.iter().map(String::as_str), "sysfs attribute")?;
        if !self.sysfs.iter().all(|a| valid_sysfs_path(a)) {
            return rule("sysfs entry is not a relative path of plain attribute names");
        }
        if self.failure_modes.len() > 64
            || self
                .failure_modes
                .iter()
                .any(|f| f.symptom.len() > 256 || f.cause.len() > 256 || f.check.len() > 256)
        {
            return rule("failure modes are too many or too long");
        }
        if let Some(name) = &self.safety {
            if !valid_name(name) {
                return rule("safety table name is not [a-z0-9_.]{1,32}");
            }
        }
        unique(self.capabilities.iter().map(Capability::name), "capability")?;
        for cap in &self.capabilities {
            let chans = cap.channels();
            unique(chans.iter().copied(), "capability channel")?;
            for name in chans {
                if !valid_name(name) {
                    return rule("capability channel name is not [a-z0-9_.]{1,32}");
                }
                if self.channel(name).is_none() {
                    return rule("capability names a channel that is not declared");
                }
            }
        }
        Ok(())
    }

    /// The channel named `name`.
    pub fn channel(&self, name: &str) -> Option<&ChannelDecl> {
        self.channels.iter().find(|c| c.name == name)
    }

    /// The effect class of setting `setting` to `value`, from this manifest.
    pub fn setting_effect(&self, setting: &str, value: &str) -> Option<ConfigEffect> {
        self.settings
            .iter()
            .find(|s| s.name == setting)?
            .values
            .iter()
            .find(|v| v.value == value)
            .map(|v| v.effect)
    }

    /// The write list entry named `name`.
    pub fn write(&self, name: &str) -> Option<&WriteDecl> {
        self.writes.iter().find(|w| w.name == name)
    }
}

fn check_slots(slots: &[Slot]) -> Result<(), ManifestError> {
    for s in slots {
        if !valid_name(s.name()) {
            return rule("slot name is not [a-z0-9_.]{1,32}");
        }
        match s {
            Slot::Word { values, .. } => {
                if values.is_empty() || values.len() > 64 || !values.iter().all(|v| word_ok(v)) {
                    return rule("word slot values are empty or not plain words");
                }
            }
            Slot::Int { min, max, .. } => {
                if min > max {
                    return rule("int slot has min above max");
                }
            }
            Slot::Hex { digits, .. } => {
                if !(1..=8).contains(digits) {
                    return rule("hex slot takes 1 to 8 digits");
                }
            }
        }
    }
    Ok(())
}

fn unique<'a>(names: impl Iterator<Item = &'a str>, what: &str) -> Result<(), ManifestError> {
    let mut seen = std::collections::BTreeSet::new();
    for n in names {
        if !seen.insert(n) {
            return rule(format!("duplicate {what} name"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const SAMPLE: &str = r#"{
      "schema": 1,
      "driver": {"name":"acme.meter","version":"1.2.3-rc+1",
        "protocol_min":{"major":1,"minor":0},"protocol_max":{"major":1,"minor":0},
        "license":"Apache-2.0","source_repository":"https://example.invalid/x","source_commit":"abc"},
      "families": [{"model":"M1","probe":"*IDN? names M1"}],
      "links": ["serial"],
      "channels": [{"name":"primary","quantity":"volt_dc","unit":"V","min":"-1000","max":"1000","resolution":null,"accuracy":null}],
      "settings": [{"name":"function","values":[{"value":"volt_dc","effect":"instrument_only"},{"value":"res","effect":"applies_stimulus"}]}],
      "writes": [
        {"name":"idn","template":"*IDN?","slots":[],"effect":"instrument_only","setting":null},
        {"name":"conf","template":"CONF:{fn}","slots":[{"kind":"word","name":"fn","values":["volt_dc","res"]}],"effect":"instrument_only","setting":"function"},
        {"name":"range","template":"RANGE {n}","slots":[{"kind":"int","name":"n","min":1,"max":5}],"effect":"instrument_only","setting":null}
      ]
    }"#;

    fn sample() -> Manifest {
        Manifest::parse(SAMPLE.as_bytes()).unwrap()
    }

    fn with_caps(list: &str) -> String {
        SAMPLE.replacen(
            "\"links\"",
            &format!("\"capabilities\": {list}, \"links\""),
            1,
        )
    }

    #[test]
    fn regression_534_safety_table_manifest_without_safety_parses_and_keeps_its_bytes() {
        let m = sample();
        assert_eq!(m.safety, None);
        assert!(!serde_json::to_string(&m).unwrap().contains("safety"));
    }

    #[test]
    fn regression_534_safety_table_manifest_name_round_trips_and_a_bad_name_is_refused() {
        let with = |name: &str| {
            SAMPLE.replacen(
                "\"links\"",
                &format!("\"safety\": \"{name}\", \"links\""),
                1,
            )
        };
        let m = Manifest::parse(with("scpi_meter").as_bytes()).unwrap();
        assert_eq!(m.safety.as_deref(), Some("scpi_meter"));
        for bad in ["", "Scpi", "a/b", "../x", "a-b", "x y", &"a".repeat(33)] {
            assert!(Manifest::parse(with(bad).as_bytes()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn regression_534_manifest_capabilities_absent_parses_and_keeps_its_bytes() {
        let m = sample();
        assert!(m.capabilities.is_empty());
        assert!(!serde_json::to_string(&m).unwrap().contains("capabilities"));
    }

    #[test]
    fn regression_534_manifest_capabilities_each_round_trips() {
        let list = r#"[{"kind":"capture"},{"kind":"listen_quiet"},{"kind":"dial"},
            {"kind":"energy","voltage_channel":"primary","current_channel":"primary2"}]"#
            .replace("primary2", "secondary");
        let with_sec = with_caps(&list).replacen(
            "\"channels\": [",
            "\"channels\": [{\"name\":\"secondary\",\"quantity\":\"curr_dc\",\"unit\":\"A\"},",
            1,
        );
        let m = Manifest::parse(with_sec.as_bytes()).unwrap();
        assert_eq!(m.capabilities.len(), 4);
        let again: Manifest = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        assert_eq!(again, m);
        let joint = with_caps(
            r#"[{"kind":"joint","tip":"primary","setpoint":"secondary","heater":"heat"}]"#,
        )
        .replacen(
            "\"channels\": [",
            "\"channels\": [{\"name\":\"secondary\",\"quantity\":\"temp\",\"unit\":\"°C\"},{\"name\":\"heat\",\"quantity\":\"power\",\"unit\":\"W\"},",
            1,
        );
        let m = Manifest::parse(joint.as_bytes()).unwrap();
        assert!(matches!(m.capabilities[0], Capability::Joint { .. }));
        let again: Manifest = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        assert_eq!(again, m);
    }

    #[test]
    fn regression_534_manifest_capabilities_unknown_is_refused() {
        for bad in [
            r#"[{"kind":"teleport"}]"#,
            r#"[{"kind":"capture","extra":1}]"#,
            r#"[{"kind":"dial","extra":1}]"#,
            r#"[{"kind":"listen_quiet","extra":1}]"#,
            r#"[{"kind":"energy","voltage_channel":"primary","current_channel":"secondary","extra":1}]"#,
            r#"["capture"]"#,
            r#"[{"kind":"energy","voltage_channel":"primary"}]"#,
        ] {
            assert!(
                matches!(
                    Manifest::parse(with_caps(bad).as_bytes()),
                    Err(ManifestError::Json(_))
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn regression_534_manifest_capabilities_duplicate_is_refused() {
        for bad in [
            r#"[{"kind":"dial"},{"kind":"dial"}]"#,
            r#"[{"kind":"energy","voltage_channel":"primary","current_channel":"primary"}]"#,
        ] {
            assert!(
                matches!(
                    Manifest::parse(with_caps(bad).as_bytes()),
                    Err(ManifestError::Rule(_))
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn regression_534_manifest_capabilities_bad_channel_name_is_refused() {
        for bad in ["Primary", "a/b", "", "missing"] {
            let list = format!(
                r#"[{{"kind":"energy","voltage_channel":"{bad}","current_channel":"primary"}}]"#
            );
            assert!(
                matches!(
                    Manifest::parse(with_caps(&list).as_bytes()),
                    Err(ManifestError::Rule(_))
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn patterns() {
        assert!(valid_name("vendor.family_2"));
        assert!(!valid_name("Vendor"));
        assert!(!valid_name(""));
        assert!(!valid_name(&"a".repeat(33)));
        assert!(!valid_name("a/b"));
        assert!(valid_version("1.2.3-rc+1"));
        assert!(!valid_version("1 2"));
        assert!(!valid_version("V1"));
    }

    #[test]
    fn a_good_manifest_parses_and_a_path_name_is_refused() {
        let m = sample();
        assert_eq!(m.driver.name, "acme.meter");
        assert_eq!(
            m.setting_effect("function", "res"),
            Some(ConfigEffect::AppliesStimulus)
        );
        assert!(m.setting_effect("function", "nope").is_none());
        let bad = SAMPLE.replace("acme.meter", "../evil");
        assert!(matches!(
            Manifest::parse(bad.as_bytes()),
            Err(ManifestError::Rule(_))
        ));
        let extra = SAMPLE.replacen("\"schema\": 1,", "\"schema\": 1, \"extra\": 1,", 1);
        assert!(matches!(
            Manifest::parse(extra.as_bytes()),
            Err(ManifestError::Json(_))
        ));
    }

    #[test]
    fn a_sysfs_entry_must_be_a_plain_name_or_a_relative_path_of_plain_names() {
        let with =
            |list: &str| SAMPLE.replacen("\"links\"", &format!("\"sysfs\": {list}, \"links\""), 1);
        assert!(Manifest::parse(with(r#"["name","in0_input","w1_slave"]"#).as_bytes()).is_ok());
        assert!(Manifest::parse(
            with(r#"["class/thermal/thermal_zone0/temp","sys/kernel/osrelease"]"#).as_bytes()
        )
        .is_ok());
        for bad in [
            r#"["../name"]"#,
            r#"["/etc/passwd"]"#,
            r#"["a//b"]"#,
            r#"["a/"]"#,
            r#"["a/../b"]"#,
            r#"["a/./b"]"#,
            r#"["a/b/c/d/e/f/g"]"#,
            r#"[".."]"#,
            r#"["."]"#,
            r#"["a\\b"]"#,
            r#"["name","name"]"#,
            r#"[""]"#,
        ] {
            assert!(Manifest::parse(with(bad).as_bytes()).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_range_bound_must_be_a_plain_decimal() {
        let m = sample();
        assert_eq!(m.channel("primary").unwrap().min_f64(), Some(-1000.0));
        let bad = SAMPLE.replace("\"max\":\"1000\"", "\"max\":\"1e999\"");
        assert!(Manifest::parse(bad.as_bytes()).is_err());
    }

    #[test]
    fn frames_are_built_from_typed_slots_only() {
        let m = sample();
        let conf = m.write("conf").unwrap();
        assert_eq!(conf.render(&["res".into()]).unwrap(), b"CONF:res\n");
        assert!(conf.render(&["curr".into()]).is_err());
        assert!(conf.render(&["res;*RST".into()]).is_err());
        assert!(conf.render(&["res\n*RST".into()]).is_err());
        assert!(conf.render(&[]).is_err());
        let range = m.write("range").unwrap();
        assert_eq!(range.render(&["3".into()]).unwrap(), b"RANGE 3\n");
        assert!(range.render(&["6".into()]).is_err());
        assert!(range.render(&["03".into()]).is_err());
        assert!(range.render(&["+3".into()]).is_err());
        assert!(m.write("idn").unwrap().render(&[]).unwrap() == b"*IDN?\n");
    }

    #[test]
    fn raw_bytes_map_back_to_a_frame() {
        let m = sample();
        let conf = m.write("conf").unwrap();
        assert_eq!(
            conf.parse(b"CONF:volt_dc\n"),
            Some(vec!["volt_dc".to_owned()])
        );
        assert_eq!(conf.parse(b"CONF:curr\n"), None);
        assert_eq!(
            m.write("range").unwrap().parse(b"RANGE 4"),
            Some(vec!["4".to_owned()])
        );
        assert_eq!(m.write("idn").unwrap().parse(b"*IDN?\r\n"), Some(vec![]));
        assert_eq!(m.write("idn").unwrap().parse(b"*IDN?;*RST\n"), None);
    }

    #[test]
    fn a_channel_accepts_its_quantity_and_its_alternatives_within_bounds() {
        let text = SAMPLE.replace(
            "\"resolution\":null,\"accuracy\":null}",
            "\"resolution\":null,\"accuracy\":null,\"alternatives\":[{\"quantity\":\"res\",\"unit\":\"\u{3a9}\",\"min\":\"0\",\"max\":\"100\"},{\"quantity\":\"temp\",\"unit\":null,\"min\":null,\"max\":null}]}",
        );
        let m = Manifest::parse(text.as_bytes()).unwrap();
        let c = m.channel("primary").unwrap();
        let id = |s: &str| Ident::new(s).unwrap();
        let unit = |s: &str| Unit::new(s).unwrap();
        assert!(c.accepts(&id("volt_dc"), Some(&unit("V")), 5.0));
        assert!(!c.accepts(&id("volt_dc"), Some(&unit("V")), 5000.0));
        assert!(c.accepts(&id("res"), Some(&unit("\u{3a9}")), 50.0));
        assert!(!c.accepts(&id("res"), Some(&unit("\u{3a9}")), 500.0));
        assert!(!c.accepts(&id("res"), Some(&unit("V")), 5.0));
        assert!(c.accepts(&id("temp"), None, 25.0));
        assert!(!c.accepts(&id("temp"), Some(&unit("V")), 25.0));
        assert!(!c.accepts(&id("curr_dc"), Some(&unit("A")), 1.0));
        assert!(!m
            .channel("primary")
            .unwrap()
            .accepts(&id("volt_dc"), None, 1.0));
    }

    /// A channel with no unit (a flag, a level, a count) takes only an
    /// observation with no unit, and a manifest that omits `unit` is valid
    /// (the radar and the taps, #534 steps 5 and 6).
    #[test]
    fn a_channel_without_a_unit_accepts_only_a_unitless_observation() {
        let text = SAMPLE.replace(
            "\"quantity\":\"volt_dc\",\"unit\":\"V\"",
            "\"quantity\":\"flag\"",
        );
        let m = Manifest::parse(text.as_bytes()).unwrap();
        let c = m.channel("primary").unwrap();
        assert_eq!(c.unit, None);
        let id = |s: &str| Ident::new(s).unwrap();
        assert!(c.accepts(&id("flag"), None, 1.0));
        assert!(!c.accepts(&id("flag"), Some(&Unit::new("V").unwrap()), 1.0));
        assert!(!c.accepts(&id("level"), None, 1.0));
        // It writes back without the key, so the bytes that were hashed
        // stay what a reader of the manifest sees.
        assert!(!serde_json::to_string(&m).unwrap().contains("\"unit\":null"));
    }

    #[test]
    fn a_template_with_a_semicolon_or_a_stray_slot_is_refused() {
        let bad = SAMPLE.replace("\"*IDN?\"", "\"*IDN?;*RST\"");
        assert!(Manifest::parse(bad.as_bytes()).is_err());
        let bad = SAMPLE.replace("RANGE {n}", "RANGE {m}");
        assert!(Manifest::parse(bad.as_bytes()).is_err());
    }

    fn decl(json: &str) -> CommandDecl {
        serde_json::from_str(json).unwrap()
    }

    const READ_VALUE: &str = r#"{"name":"read_value","program":"busctl",
        "argv":["--system","--timeout={timeout}","call","org.bluez","{device}/service{svc}/char{chr}","org.bluez.GattCharacteristic1","ReadValue","a{{sv}}","0"],
        "slots":[{"kind":"int","name":"timeout","min":1,"max":10},{"kind":"hex","name":"svc","digits":4},{"kind":"hex","name":"chr","digits":4}],
        "fixed":["device"],"effect":"query","max_stdout_bytes":16384,"deadline_ms":5000}"#;

    /// #534 step 7: the daemon builds the argument vector, one value per
    /// slot, with the object path made from the link's fixed part and typed
    /// hex slots, so a driver cannot name any other path.
    #[test]
    fn a_command_builds_its_argv_from_typed_slots_and_the_links_fixed_values() {
        let ok = decl(READ_VALUE);
        let fixed = BTreeMap::from([(
            "device".to_owned(),
            "/org/bluez/hci0/dev_00_00_5E_00_53_01".to_owned(),
        )]);
        let args = ["3".to_owned(), "0010".to_owned(), "0011".to_owned()];
        let argv = ok.render(&args, &fixed).unwrap();
        assert_eq!(argv[1], "--timeout=3");
        assert_eq!(
            argv[4],
            "/org/bluez/hci0/dev_00_00_5E_00_53_01/service0010/char0011"
        );
        // `{{` and `}}` are a literal brace: a D-Bus signature.
        assert_eq!(argv[7], "a{sv}");
        for bad in [
            ["3", "0010", "001"],
            ["3", "0010", "00110"],
            ["3", "0010", "00G1"],
            ["3", "0010", "../.."],
            ["3", "0010", "0011/x"],
            ["3", "0010", "00 1"],
            ["11", "0010", "0011"],
            ["0", "0010", "0011"],
            ["03", "0010", "0011"],
        ] {
            let args = bad.map(str::to_owned);
            assert!(ok.render(&args, &fixed).is_err(), "{bad:?}");
        }
        assert!(ok.render(&args[..2], &fixed).is_err());
        assert!(ok.render(&args, &BTreeMap::new()).is_err());
    }

    #[test]
    fn a_manifest_with_a_bad_command_is_not_admitted() {
        let good = READ_VALUE.to_owned();
        let with = |command: &str| {
            SAMPLE.replace(
                "\"writes\": [",
                &format!("\"commands\": [{command}], \"writes\": ["),
            )
        };
        assert!(Manifest::parse(with(&good).as_bytes()).is_ok());
        for bad in [
            good.replace("\"program\":\"busctl\"", "\"program\":\"/usr/bin/busctl\""),
            good.replace("\"deadline_ms\":5000", "\"deadline_ms\":60001"),
            good.replace("\"deadline_ms\":5000", "\"deadline_ms\":99"),
            good.replace("\"max_stdout_bytes\":16384", "\"max_stdout_bytes\":0"),
            good.replace("\"max_stdout_bytes\":16384", "\"max_stdout_bytes\":24577"),
            good.replace("\"fixed\":[\"device\"]", "\"fixed\":[]"),
            good.replace("\"fixed\":[\"device\"]", "\"fixed\":[\"device\",\"extra\"]"),
            good.replace("\"digits\":4", "\"digits\":9"),
            good.replace("\"--system\"", "\"--sys;tem\""),
            good.replace("\"ReadValue\"", "\"{nope}\""),
        ] {
            assert!(Manifest::parse(with(&bad).as_bytes()).is_err(), "{bad}");
        }
        // An unknown field is refused, as everywhere in the manifest.
        let extra = good.replace("\"effect\"", "\"shell\":\"yes\",\"effect\"");
        assert!(Manifest::parse(with(&extra).as_bytes()).is_err());
    }
}
