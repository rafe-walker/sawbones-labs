//! The write-result/0.1 receipt (#538), with no MCP dependency.
//!
//! Pure: this module builds a receipt's JSON and its first line from what a
//! commit found. It reads no clock, writes no journal and talks to no
//! transport, so a host's own non-MCP code (a CLI, a web view) produces the
//! same bytes the MCP tool does. The result for MCP is the JSON from
//! [`Receipt::to_json`] as `structuredContent` and [`Receipt::first_line`] as
//! the first line of the text content.
//!
//! ## One way to say what happened
//!
//! A [`Situation`] is a row of the outcome table. [`Receipt::new`] derives
//! `outcome`, `repeat`, the error flag and the optional code from it, so a
//! caller never names a pairing the table does not have (`applied` with
//! `read_first`, say). What the items and the rest of the input must look
//! like for a row is checked too; a combination the table does not allow is a
//! [`ReceiptError`], not a receipt.
//!
//! ## What a host adds
//!
//! The `mws` section is the same for every host. A host's own facts (the
//! S.A.W. bench puts its lane, latch and proofs in a `saw` section) go in
//! [`ReceiptInput::ext`], written as a sibling top-level key.
//!
//! ## Undo and handles
//!
//! Each [`Item`] may carry the value it replaced (`before`), so that a host
//! can build a reverse plan from the receipt. Bindings of batch-local
//! handles (`$e1`) to the real ids they became are written under `handles`
//! when there are any.
//!
//! ## `accepted`
//!
//! The outcome table has a fifth word, `accepted` (waiting for the owner,
//! code `awaiting_approval`), because the table uses it one way everywhere.

use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fmt;

/// The shape tag of a write result.
pub const SHAPE: &str = "write-result/0.1";

/// What the call did, in MWS words.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Outcome {
    /// Every step landed and was shown.
    Applied,
    /// Nothing is in effect (refused, declined, or landed and fully put back).
    NotApplied,
    /// Some of it is in effect.
    Partial,
    /// Whether it took effect is not known.
    Unknown,
    /// Waiting for the owner's approval.
    Accepted,
}

/// Whether sending the same call again is safe, and with what.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Repeat {
    /// No: it already happened.
    No,
    /// Yes: nothing happened, a retry is a fresh attempt.
    Yes,
    /// Retry with the same idempotency key.
    SameKey,
    /// Read the named state first.
    ReadFirst,
}

/// The MWS word for one step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ItemOutcome {
    /// The step landed and was shown.
    Applied,
    /// The step did not take effect (a put-back step carries
    /// [`Code::RolledBack`] in [`Item::code`]).
    NotApplied,
    /// An earlier step stopped the list before this one.
    NotAttempted,
    /// Sent, and no answer or a contradicting one.
    Unknown,
}

impl ItemOutcome {
    /// Landed in the sense the operation declares.
    fn landed(self) -> bool {
        matches!(self, Self::Applied)
    }
}

/// What the host promises about its own state and records.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Guarantee {
    /// Every step lands, or the state equals what it was.
    AllOrNothing,
    /// Steps run in order and stop at the first failure; nothing is undone.
    OrderedStop,
    /// Every step lands, or each landed step's inverse runs in reverse
    /// order.
    Compensated,
}

impl Guarantee {
    /// Whether a landed step may be put back under this guarantee.
    fn undoes(self) -> bool {
        !matches!(self, Self::OrderedStop)
    }
}

/// The custom codes declared in the output schema, and the ones the
/// outcome table and the key rules add.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Code {
    /// A step landed and was put back (item code).
    RolledBack,
    /// Waiting for the owner.
    AwaitingApproval,
    /// The owner declined.
    ApprovalDeclined,
    /// 120 s passed.
    ApprovalExpired,
    /// A plan must be made again (the host voided it).
    ReplanAfterClear,
    /// Committed through the wrong tool.
    WrongTool,
    /// A version came from a partial read.
    VersionFromPartialRead,
    /// An irreversible step is not last.
    IrreversibleNotLast,
    /// `if_version` is required for this kind.
    VersionRequired,
    /// Same key, different request.
    IdempotencyKeyReused,
    /// Steps are running.
    InProgress,
    /// Approved, but a restart or new taint voided it.
    NotPermitted,
}

impl Code {
    /// The code as the design writes it.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RolledBack => "rolled_back",
            Self::AwaitingApproval => "awaiting_approval",
            Self::ApprovalDeclined => "approval_declined",
            Self::ApprovalExpired => "approval_expired",
            Self::ReplanAfterClear => "replan_after_clear",
            Self::WrongTool => "wrong_tool",
            Self::VersionFromPartialRead => "version_from_partial_read",
            Self::IrreversibleNotLast => "irreversible_not_last",
            Self::VersionRequired => "version_required",
            Self::IdempotencyKeyReused => "idempotency_key_reused",
            Self::InProgress => "in_progress",
            Self::NotPermitted => "not_permitted",
        }
    }
}

/// One row of the outcome table.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Situation {
    /// Every step landed and was shown.
    Applied,
    /// Refused before any effect. `conflict`: the refusal is a version
    /// conflict, so the read comes first. The key is released.
    Refused {
        /// A conflict (`read_first`) rather than any other refusal.
        conflict: bool,
        /// The typed code, when one names the refusal.
        code: Option<Code>,
    },
    /// Waiting for the owner; code `awaiting_approval`.
    AwaitingApproval,
    /// The owner declined; nothing was sent; the key is released.
    ApprovalDeclined,
    /// 120 s passed; nothing was sent; the key is released.
    ApprovalExpired,
    /// Approved, then a restart or new taint came; the approval is void.
    NotPermitted,
    /// Steps are running; code `in_progress`.
    InProgress,
    /// Sent, and no answer or a contradicting one.
    Unknown,
    /// Stopped mid-list, nothing undone (`ordered_stop`).
    Partial,
    /// Landed, then fully put back.
    RolledBack,
    /// The put-back failed; part of the change remains.
    PutBackFailed,
    /// Same key, same request, again: the first outcome, `replayed: true`.
    Replay {
        /// When the original call ran, as the caller writes it.
        original_at: String,
        /// The first call's situation (a settled one).
        original: Box<Situation>,
    },
}

impl Situation {
    fn outcome(&self) -> Outcome {
        match self {
            Self::Applied => Outcome::Applied,
            Self::Refused { .. }
            | Self::ApprovalDeclined
            | Self::ApprovalExpired
            | Self::NotPermitted
            | Self::RolledBack => Outcome::NotApplied,
            Self::AwaitingApproval => Outcome::Accepted,
            Self::InProgress | Self::Unknown => Outcome::Unknown,
            Self::Partial | Self::PutBackFailed => Outcome::Partial,
            Self::Replay { original, .. } => original.outcome(),
        }
    }

    fn repeat(&self) -> Repeat {
        match self {
            Self::Applied => Repeat::No,
            Self::Refused { conflict, .. } => {
                if *conflict {
                    Repeat::ReadFirst
                } else {
                    Repeat::Yes
                }
            }
            Self::ApprovalDeclined | Self::ApprovalExpired | Self::NotPermitted => Repeat::Yes,
            Self::AwaitingApproval | Self::InProgress => Repeat::SameKey,
            Self::Unknown | Self::Partial | Self::RolledBack | Self::PutBackFailed => {
                Repeat::ReadFirst
            }
            Self::Replay { original, .. } => original.repeat(),
        }
    }

    fn code(&self) -> Option<Code> {
        match self {
            Self::Refused { code, .. } => *code,
            Self::AwaitingApproval => Some(Code::AwaitingApproval),
            Self::ApprovalDeclined => Some(Code::ApprovalDeclined),
            Self::ApprovalExpired => Some(Code::ApprovalExpired),
            Self::NotPermitted => Some(Code::NotPermitted),
            Self::InProgress => Some(Code::InProgress),
            Self::Replay { original, .. } => original.code(),
            _ => None,
        }
    }

    /// Whether any step may have taken effect (the first line then cannot
    /// say nothing changed).
    fn may_have_effect(&self) -> bool {
        matches!(
            self,
            Self::Applied
                | Self::InProgress
                | Self::Unknown
                | Self::Partial
                | Self::RolledBack
                | Self::PutBackFailed
        ) || matches!(self, Self::Replay { original, .. } if original.may_have_effect())
    }
}

/// What the receipt is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectRef {
    /// `plan`, or the kind of the one object on the direct path.
    pub kind: String,
    /// Its id (`pl-7`).
    pub id: String,
    /// Its scope.
    pub scope: String,
}

/// One step of the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// Position in the list, from 0.
    pub index: usize,
    /// The step's kind (`ticket.create`).
    pub step: String,
    /// The object id it made or touched.
    pub id: Option<String>,
    /// The object's version afterwards.
    pub version: Option<String>,
    /// What happened to it.
    pub outcome: ItemOutcome,
    /// A code for this step (`rolled_back` on a put-back step).
    pub code: Option<Code>,
    /// The value the step replaced, kept so a reverse plan can be built.
    pub before: Option<Value>,
}

/// One value that moved, by pointer.
#[derive(Clone, Debug, PartialEq)]
pub struct ValueChange {
    /// JSON pointer of the value.
    pub pointer: String,
    /// What it was.
    pub from: Value,
    /// What it is.
    pub to: Value,
}

/// The journal entry that holds the intent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Journal {
    /// Entry id (`jr-205`).
    pub entry: String,
    /// Its hash.
    pub sha256: String,
}

/// Everything [`Receipt::new`] needs.
#[derive(Clone, Debug, PartialEq)]
pub struct ReceiptInput {
    /// The tool (or other entry point) that took the commit; written as
    /// `operation`.
    pub operation: String,
    /// Which row of the outcome table this is.
    pub situation: Situation,
    /// What the call was about.
    pub object: ObjectRef,
    /// Pointers of the state that changed.
    pub changed: Vec<String>,
    /// Every step, in order.
    pub items: Vec<Item>,
    /// The guarantee the plan was committed under.
    pub guarantee: Guarantee,
    /// Values that moved.
    pub values: Vec<ValueChange>,
    /// The journal entry; required when any step may have run.
    pub journal: Option<Journal>,
    /// Batch-local handles and the real ids they became (handle to id);
    /// written under `handles` when not empty.
    pub handles: BTreeMap<String, String>,
    /// Who wrote it: written as `principal` with the agent and the session
    /// (the session is recorded even though idempotency keys are scoped to
    /// the agent alone).
    pub principal: crate::principal::Principal,
    /// A host extension, written as a sibling of `mws` at the top level
    /// (S.A.W. passes `("saw", {...})`). The key must not be `mws`.
    pub ext: Option<(String, Value)>,
}

/// A combination the outcome table does not allow.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReceiptError {
    /// What was wrong, in a sentence.
    Invalid(&'static str),
}

impl fmt::Display for ReceiptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(why) => write!(f, "invalid receipt: {why}"),
        }
    }
}

impl std::error::Error for ReceiptError {}

fn bad<T>(why: &'static str) -> Result<T, ReceiptError> {
    Err(ReceiptError::Invalid(why))
}

/// A checked write-result receipt.
#[derive(Clone, Debug, PartialEq)]
pub struct Receipt {
    input: ReceiptInput,
    applied_count: usize,
}

impl Receipt {
    /// Check `input` against the outcome table and build the receipt.
    ///
    /// # Errors
    /// [`ReceiptError`] when the items, guarantee, journal or extension do
    /// not fit the situation.
    pub fn new(input: ReceiptInput) -> Result<Self, ReceiptError> {
        if input.items.iter().enumerate().any(|(i, it)| it.index != i) {
            return bad("item indexes must run 0, 1, 2 in order");
        }
        if matches!(&input.ext, Some((key, _)) if key.is_empty() || key == "mws") {
            return bad("the extension key must be set and must not be mws");
        }
        if let Situation::Replay { original, .. } = &input.situation {
            let settled = matches!(
                **original,
                Situation::Applied
                    | Situation::Unknown
                    | Situation::Partial
                    | Situation::RolledBack
                    | Situation::PutBackFailed
            );
            if !settled {
                return bad("only a settled outcome is replayed; a released key is a fresh call");
            }
        }
        let core = match &input.situation {
            Situation::Replay { original, .. } => &**original,
            other => other,
        };
        if input.items.iter().any(|it| {
            it.code.is_some_and(|c| c == Code::RolledBack) && it.outcome != ItemOutcome::NotApplied
        }) {
            return bad("only a not_applied step can carry the code rolled_back");
        }
        check_core(core, &input)?;
        if core.may_have_effect() && input.journal.is_none() {
            return bad("a call that may have run a step has a journal entry");
        }
        let applied_count = input.items.iter().filter(|i| i.outcome.landed()).count();
        Ok(Self {
            input,
            applied_count,
        })
    }

    /// The outcome word.
    #[must_use]
    pub fn outcome(&self) -> Outcome {
        self.input.situation.outcome()
    }

    /// The repeat word.
    #[must_use]
    pub fn repeat(&self) -> Repeat {
        self.input.situation.repeat()
    }

    /// `isError`: true exactly for a refusal before any effect.
    #[must_use]
    pub fn is_error(&self) -> bool {
        matches!(self.input.situation, Situation::Refused { .. })
    }

    /// The first line of the result text.
    #[must_use]
    pub fn first_line(&self) -> String {
        let core = match &self.input.situation {
            Situation::Replay { original, .. } => &**original,
            other => other,
        };
        let n = self.applied_count;
        let plural = if n == 1 { "step" } else { "steps" };
        match &self.input.situation {
            Situation::Replay { original_at, .. } => format!(
                "Same key, same request: the original call ran at {original_at}; no new effect. {}",
                base_sentence(core, n, plural)
            ),
            s => base_sentence(s, n, plural),
        }
    }

    /// The receipt as JSON: the `mws` block, and the host's extension (if
    /// any) beside it.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let i = &self.input;
        let items: Vec<Value> = i
            .items
            .iter()
            .map(|it| {
                let mut m = Map::new();
                m.insert("index".into(), json!(it.index));
                m.insert("step".into(), json!(it.step));
                if let Some(id) = &it.id {
                    m.insert("id".into(), json!(id));
                }
                if let Some(v) = &it.version {
                    m.insert("version".into(), json!(v));
                }
                m.insert("outcome".into(), json!(it.outcome));
                if let Some(c) = it.code {
                    m.insert("code".into(), json!(c));
                }
                if let Some(b) = &it.before {
                    m.insert("before".into(), b.clone());
                }
                Value::Object(m)
            })
            .collect();
        let mut mws = Map::new();
        mws.insert("shape".into(), json!(SHAPE));
        mws.insert("outcome".into(), json!(self.outcome()));
        mws.insert("repeat".into(), json!(self.repeat()));
        if let Some(c) = i.situation.code() {
            mws.insert("code".into(), json!(c));
        }
        if matches!(i.situation, Situation::Replay { .. }) {
            mws.insert("replayed".into(), json!(true));
        }
        mws.insert("operation".into(), json!(i.operation));
        mws.insert("applied_count".into(), json!(self.applied_count));
        mws.insert(
            "object".into(),
            json!({"type": i.object.kind, "id": i.object.id, "scope": i.object.scope}),
        );
        mws.insert("changed".into(), json!(i.changed));
        mws.insert("items".into(), Value::Array(items));
        mws.insert("guarantee".into(), json!(i.guarantee));
        {
            mws.insert(
                "values".into(),
                Value::Array(
                    i.values
                        .iter()
                        .map(|v| json!({"pointer": v.pointer, "from": v.from, "to": v.to}))
                        .collect(),
                ),
            );
        }
        if let Some(j) = &i.journal {
            mws.insert(
                "journal".into(),
                json!({"entry": j.entry, "sha256": j.sha256}),
            );
        }
        if !i.handles.is_empty() {
            mws.insert("handles".into(), json!(i.handles));
        }
        mws.insert("principal".into(), json!(i.principal));
        let mut out = Map::new();
        out.insert("mws".into(), Value::Object(mws));
        if let Some((key, value)) = &i.ext {
            out.insert(key.clone(), value.clone());
        }
        Value::Object(out)
    }
}

fn base_sentence(s: &Situation, n: usize, plural: &str) -> String {
    match s {
        Situation::Applied => format!("Applied: {n} {plural} landed and were shown."),
        Situation::Refused { code, .. } => match code {
            Some(c) => format!(
                "Nothing was changed: the call was refused before any step ran ({}).",
                c.as_str()
            ),
            None => "Nothing was changed: the call was refused before any step ran.".to_owned(),
        },
        Situation::AwaitingApproval => "Nothing was changed yet: waiting for the owner; \
             retry with the same key to get the same approval id."
            .to_owned(),
        Situation::ApprovalDeclined => {
            "Nothing was changed: the owner declined; nothing was sent.".to_owned()
        }
        Situation::ApprovalExpired => {
            "Nothing was changed: 120 s passed without an answer; nothing was sent.".to_owned()
        }
        Situation::NotPermitted => "Nothing was changed: the approval is void (a restart or \
             a new taint came before it ran); nothing was sent."
            .to_owned(),
        Situation::InProgress => {
            "Steps are running; the outcome is not known yet. Retry with the same key.".to_owned()
        }
        Situation::Unknown => "Sent, with no answer or a contradicting one: the outcome is \
             unknown. Read first to see what happened."
            .to_owned(),
        Situation::Partial => format!(
            "Stopped partway: {n} {plural} landed, later steps were not attempted and nothing \
             was undone. Read first."
        ),
        Situation::RolledBack => "Landed, then fully put back: the state equals what it was \
             before; it passed through the intermediate state. Read first."
            .to_owned(),
        Situation::PutBackFailed => "Putting things back failed: part of the change remains. \
             Read first."
            .to_owned(),
        Situation::Replay { original, .. } => base_sentence(original, n, plural),
    }
}

fn check_core(core: &Situation, i: &ReceiptInput) -> Result<(), ReceiptError> {
    let any = |f: fn(ItemOutcome) -> bool| i.items.iter().any(|it| f(it.outcome));
    let all = |f: fn(ItemOutcome) -> bool| i.items.iter().all(|it| f(it.outcome));
    let none_landed =
        |o: ItemOutcome| matches!(o, ItemOutcome::NotApplied | ItemOutcome::NotAttempted);
    let put_back =
        |it: &Item| it.outcome == ItemOutcome::NotApplied && it.code == Some(Code::RolledBack);
    match core {
        Situation::Applied => {
            if i.items.is_empty() || !all(ItemOutcome::landed) {
                return bad("applied needs at least one step and every step landed");
            }
        }
        Situation::Refused { .. }
        | Situation::AwaitingApproval
        | Situation::ApprovalDeclined
        | Situation::ApprovalExpired
        | Situation::NotPermitted => {
            if !all(none_landed) || i.items.iter().any(put_back) {
                return bad("before any effect every step is not_applied or not_attempted, and none was put back");
            }
            if !i.changed.is_empty() || !i.values.is_empty() {
                return bad("before any effect nothing changed");
            }
        }
        Situation::InProgress => {
            if i.items.iter().any(put_back) {
                return bad("a running call has put nothing back");
            }
        }
        Situation::Unknown => {
            if !any(|o| o == ItemOutcome::Unknown) {
                return bad("unknown needs a step whose outcome is unknown");
            }
        }
        Situation::Partial => {
            if i.guarantee != Guarantee::OrderedStop {
                return bad("partial with nothing undone is the ordered_stop guarantee");
            }
            if !any(|o| o == ItemOutcome::NotAttempted) || !any(ItemOutcome::landed) {
                return bad("partial needs a landed step and a step not attempted");
            }
        }
        Situation::RolledBack => {
            if !i.guarantee.undoes() {
                return bad("ordered_stop undoes nothing, so nothing is rolled back");
            }
            if !i.items.iter().any(put_back) || any(ItemOutcome::landed) {
                return bad("rolled back needs a rolled_back step and no step still landed");
            }
            if any(|o| o == ItemOutcome::Unknown) {
                return bad("a fully put-back batch has no unknown step");
            }
        }
        Situation::PutBackFailed => {
            if !i.guarantee.undoes() {
                return bad("ordered_stop undoes nothing, so it has no put-back to fail");
            }
            if !any(ItemOutcome::landed) && !any(|o| o == ItemOutcome::Unknown) {
                return bad("a failed put-back leaves a landed or unknown step");
            }
        }
        Situation::Replay { .. } => return bad("a replay does not nest"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ItemOutcome as O;

    fn item(index: usize, outcome: ItemOutcome) -> Item {
        Item {
            index,
            step: "ticket.update".into(),
            id: Some("t1".into()),
            version: None,
            outcome,
            code: None,
            before: None,
        }
    }

    fn rolled(index: usize) -> Item {
        Item {
            code: Some(Code::RolledBack),
            ..item(index, O::NotApplied)
        }
    }

    fn input(situation: Situation, outcomes: &[ItemOutcome]) -> ReceiptInput {
        let effect = situation.may_have_effect();
        ReceiptInput {
            operation: "commit".into(),
            situation,
            object: ObjectRef {
                kind: "plan".into(),
                id: "pl-7".into(),
                scope: "tickets".into(),
            },
            changed: Vec::new(),
            items: outcomes
                .iter()
                .enumerate()
                .map(|(i, o)| item(i, *o))
                .collect(),
            guarantee: Guarantee::AllOrNothing,
            values: Vec::new(),
            journal: effect.then(|| Journal {
                entry: "jr-205".into(),
                sha256: "5d1c".into(),
            }),
            handles: BTreeMap::new(),
            principal: crate::principal::Principal {
                agent: "claude-main".into(),
                session: "s1".into(),
                assurance: crate::principal::Assurance::SelfAsserted,
            },
            ext: None,
        }
    }

    fn build(i: ReceiptInput) -> Receipt {
        Receipt::new(i).expect("valid receipt")
    }

    fn words(r: &Receipt) -> (Outcome, Repeat, bool) {
        (r.outcome(), r.repeat(), r.is_error())
    }

    #[test]
    fn applied_row() {
        let r = build(input(
            Situation::Applied,
            &[O::Applied, O::Applied, O::Applied],
        ));
        assert_eq!(words(&r), (Outcome::Applied, Repeat::No, false));
        let j = r.to_json();
        assert_eq!(j["mws"]["shape"], "write-result/0.1");
        assert_eq!(j["mws"]["outcome"], "applied");
        assert_eq!(j["mws"]["repeat"], "no");
        assert_eq!(j["mws"]["applied_count"], 3);
        assert_eq!(j["mws"]["operation"], "commit");
        assert_eq!(j["mws"]["object"]["type"], "plan");
        assert_eq!(j["mws"]["journal"]["entry"], "jr-205");
        assert!(j["mws"].get("replayed").is_none());
        assert!(j["mws"].get("code").is_none());
        assert!(j["mws"].get("handles").is_none());
        assert!(j["mws"]["items"][0].get("before").is_none());
        assert_eq!(j.as_object().map(Map::len), Some(1));
    }

    #[test]
    fn applied_needs_every_step_landed_and_a_journal() {
        assert!(Receipt::new(input(Situation::Applied, &[])).is_err());
        assert!(Receipt::new(input(Situation::Applied, &[O::Applied, O::NotAttempted])).is_err());
        let mut i = input(Situation::Applied, &[O::Applied]);
        i.journal = None;
        assert!(Receipt::new(i).is_err());
    }

    #[test]
    fn refused_row_conflict_reads_first_else_yes() {
        let conflict = Situation::Refused {
            conflict: true,
            code: None,
        };
        let r = build(input(conflict, &[O::NotApplied]));
        assert_eq!(words(&r), (Outcome::NotApplied, Repeat::ReadFirst, true));
        let other = Situation::Refused {
            conflict: false,
            code: Some(Code::WrongTool),
        };
        let r = build(input(other, &[O::NotApplied]));
        assert_eq!(words(&r), (Outcome::NotApplied, Repeat::Yes, true));
        assert_eq!(r.to_json()["mws"]["code"], "wrong_tool");
    }

    #[test]
    fn refused_cannot_claim_a_landed_step() {
        let s = Situation::Refused {
            conflict: false,
            code: None,
        };
        assert!(Receipt::new(input(s, &[O::Applied])).is_err());
    }

    #[test]
    fn refused_cannot_carry_a_rolled_back_step() {
        let s = Situation::Refused {
            conflict: false,
            code: None,
        };
        let mut i = input(s, &[O::NotApplied]);
        i.items[0] = rolled(0);
        assert!(Receipt::new(i).is_err());
    }

    #[test]
    fn only_not_applied_carries_rolled_back() {
        let mut i = input(Situation::Applied, &[O::Applied]);
        i.items[0].code = Some(Code::RolledBack);
        assert!(Receipt::new(i).is_err());
    }

    #[test]
    fn awaiting_approval_row() {
        let r = build(input(Situation::AwaitingApproval, &[O::NotAttempted]));
        assert_eq!(words(&r), (Outcome::Accepted, Repeat::SameKey, false));
        assert_eq!(r.to_json()["mws"]["code"], "awaiting_approval");
    }

    #[test]
    fn declined_expired_and_void_approval_rows() {
        for (s, code) in [
            (Situation::ApprovalDeclined, "approval_declined"),
            (Situation::ApprovalExpired, "approval_expired"),
            (Situation::NotPermitted, "not_permitted"),
        ] {
            let r = build(input(s, &[O::NotAttempted]));
            assert_eq!(words(&r), (Outcome::NotApplied, Repeat::Yes, false));
            assert_eq!(r.to_json()["mws"]["code"], code);
        }
    }

    #[test]
    fn in_progress_row() {
        let r = build(input(Situation::InProgress, &[O::Applied, O::NotAttempted]));
        assert_eq!(words(&r), (Outcome::Unknown, Repeat::SameKey, false));
        assert_eq!(r.to_json()["mws"]["code"], "in_progress");
    }

    #[test]
    fn unknown_row() {
        let r = build(input(Situation::Unknown, &[O::Unknown]));
        assert_eq!(words(&r), (Outcome::Unknown, Repeat::ReadFirst, false));
        assert!(Receipt::new(input(Situation::Unknown, &[O::Applied])).is_err());
    }

    #[test]
    fn partial_row_is_ordered_stop() {
        let mut i = input(Situation::Partial, &[O::Applied, O::NotAttempted]);
        i.guarantee = Guarantee::OrderedStop;
        let r = build(i);
        assert_eq!(words(&r), (Outcome::Partial, Repeat::ReadFirst, false));
        assert_eq!(r.to_json()["mws"]["items"][1]["outcome"], "not_attempted");
        let i = input(Situation::Partial, &[O::Applied, O::NotAttempted]);
        assert!(Receipt::new(i).is_err());
    }

    #[test]
    fn rolled_back_row() {
        let mut i = input(Situation::RolledBack, &[O::NotApplied, O::NotApplied]);
        i.items[0] = rolled(0);
        let r = build(i);
        assert_eq!(words(&r), (Outcome::NotApplied, Repeat::ReadFirst, false));
        let j = r.to_json();
        assert_eq!(j["mws"]["items"][0]["outcome"], "not_applied");
        assert_eq!(j["mws"]["items"][0]["code"], "rolled_back");
        assert_eq!(j["mws"]["applied_count"], 0);
        let mut i = input(Situation::RolledBack, &[O::NotApplied]);
        i.items[0] = rolled(0);
        i.guarantee = Guarantee::OrderedStop;
        assert!(Receipt::new(i).is_err());
        // No step carries the rolled_back code.
        let i = input(Situation::RolledBack, &[O::NotApplied]);
        assert!(Receipt::new(i).is_err());
    }

    #[test]
    fn put_back_failed_row() {
        let r = build(input(Situation::PutBackFailed, &[O::Applied, O::Unknown]));
        assert_eq!(words(&r), (Outcome::Partial, Repeat::ReadFirst, false));
        assert!(r.first_line().contains("part of the change remains"));
        let none = input(Situation::PutBackFailed, &[O::NotApplied]);
        assert!(Receipt::new(none).is_err());
    }

    #[test]
    fn replay_keeps_the_first_outcome() {
        let s = Situation::Replay {
            original_at: "2026-12-03T10:00:00Z".into(),
            original: Box::new(Situation::Applied),
        };
        let r = build(input(s, &[O::Applied]));
        assert_eq!(words(&r), (Outcome::Applied, Repeat::No, false));
        assert_eq!(r.to_json()["mws"]["replayed"], true);
    }

    #[test]
    fn replay_of_a_released_or_unsettled_call_is_refused() {
        for original in [
            Situation::AwaitingApproval,
            Situation::InProgress,
            Situation::ApprovalDeclined,
            Situation::Refused {
                conflict: false,
                code: None,
            },
        ] {
            let s = Situation::Replay {
                original_at: "t".into(),
                original: Box::new(original),
            };
            assert!(Receipt::new(input(s, &[O::NotApplied])).is_err());
        }
        let nested = Situation::Replay {
            original_at: "t".into(),
            original: Box::new(Situation::Replay {
                original_at: "t".into(),
                original: Box::new(Situation::Applied),
            }),
        };
        assert!(Receipt::new(input(nested, &[O::Applied])).is_err());
    }

    #[test]
    fn first_line_says_nothing_was_changed_for_refusals() {
        let s = Situation::Refused {
            conflict: true,
            code: Some(Code::VersionRequired),
        };
        let line = build(input(s, &[O::NotApplied])).first_line();
        assert!(line.starts_with("Nothing was changed"), "{line}");
        for s in [
            Situation::ApprovalDeclined,
            Situation::ApprovalExpired,
            Situation::NotPermitted,
        ] {
            let line = build(input(s, &[O::NotAttempted])).first_line();
            assert!(line.starts_with("Nothing was changed"), "{line}");
        }
    }

    #[test]
    fn first_line_of_a_replay_gives_the_time_and_no_new_effect() {
        let s = Situation::Replay {
            original_at: "2026-12-03T10:00:00Z".into(),
            original: Box::new(Situation::Applied),
        };
        let line = build(input(s, &[O::Applied])).first_line();
        assert!(line.contains("2026-12-03T10:00:00Z"), "{line}");
        assert!(line.contains("no new effect"), "{line}");
    }

    #[test]
    fn first_line_of_applied_counts_steps() {
        let one = build(input(Situation::Applied, &[O::Applied])).first_line();
        assert_eq!(one, "Applied: 1 step landed and were shown.");
        let two = build(input(Situation::Applied, &[O::Applied, O::Applied])).first_line();
        assert_eq!(two, "Applied: 2 steps landed and were shown.");
    }

    #[test]
    fn before_values_handles_values_and_journal_are_written() {
        let mut i = input(Situation::Applied, &[O::Applied, O::Applied]);
        i.items[1].before = Some(json!({"status": "open"}));
        i.items[1].version = Some("7".into());
        i.handles.insert("$e1".into(), "T-100".into());
        i.changed = vec!["/items/T-100".into()];
        i.values = vec![ValueChange {
            pointer: "/items/T-100/status".into(),
            from: json!("open"),
            to: json!("done"),
        }];
        let j = build(i).to_json();
        assert_eq!(j["mws"]["items"][1]["before"]["status"], "open");
        assert_eq!(j["mws"]["items"][1]["version"], "7");
        assert_eq!(j["mws"]["handles"]["$e1"], "T-100");
        assert_eq!(j["mws"]["principal"]["session"], "s1");
        assert_eq!(j["mws"]["guarantee"], json!(Guarantee::AllOrNothing));
        assert_eq!(j["mws"]["values"][0]["to"], "done");
        assert_eq!(j["mws"]["changed"][0], "/items/T-100");
    }

    #[test]
    fn a_host_extension_is_a_sibling_and_mws_is_reserved() {
        let mut i = input(Situation::Applied, &[O::Applied]);
        i.ext = Some(("saw".into(), json!({"lane": "safe"})));
        let j = build(i).to_json();
        assert_eq!(j["saw"]["lane"], "safe");
        assert_eq!(j["mws"]["shape"], "write-result/0.1");
        for key in ["mws", ""] {
            let mut i = input(Situation::Applied, &[O::Applied]);
            i.ext = Some((key.into(), json!({})));
            assert!(Receipt::new(i).is_err());
        }
    }

    #[test]
    fn item_indexes_must_run_in_order() {
        let mut i = input(Situation::Applied, &[O::Applied, O::Applied]);
        i.items[1].index = 5;
        assert!(Receipt::new(i).is_err());
    }

    #[test]
    fn code_words_match_their_serialized_form() {
        for c in [
            Code::RolledBack,
            Code::AwaitingApproval,
            Code::ApprovalDeclined,
            Code::ApprovalExpired,
            Code::ReplanAfterClear,
            Code::WrongTool,
            Code::VersionFromPartialRead,
            Code::IrreversibleNotLast,
            Code::VersionRequired,
            Code::IdempotencyKeyReused,
            Code::InProgress,
            Code::NotPermitted,
        ] {
            assert_eq!(json!(c), json!(c.as_str()));
        }
    }
}
