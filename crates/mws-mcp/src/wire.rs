//! The wire shapes: tool definitions and the JSON the tools return.
//!
//! Tool names, argument names and the error shape follow S.A.W.'s
//! `sawbones-mvp-host` where they are generic (`plan` takes `ops`, each with
//! `op`, `target`, `args`, `if_version`; `invoke_safe` and `session_query`
//! take `idempotency_key`; an error is `isError: true` with
//! `structuredContent.error.code`).

use mws_engine::engine::{PlanRecord, PlanRefusal};
use mws_engine::hold::{Hold, HoldRefusal};
use mws_engine::step::Step;
use rmcp::model::{CallToolResult, JsonObject, Tool, ToolAnnotations};
use serde_json::{json, Map, Value};
use std::sync::Arc;

/// The built-in tool names.
pub const TOOL_NAMES: [&str; 6] = [
    "plan",
    "invoke_safe",
    "session_query",
    "hold_acquire",
    "hold_release",
    "hold_list",
];

/// A successful tool result: the value as `structuredContent` and as one
/// line of text.
#[must_use]
pub fn tool_ok(value: Value) -> CallToolResult {
    CallToolResult::structured(value)
}

/// A domain answer that is a refusal: `isError: true` and
/// `structuredContent.error = {code, message}`.
#[must_use]
pub fn tool_error(code: &str, message: &str) -> CallToolResult {
    CallToolResult::structured_error(json!({"error": {"code": code, "message": message}}))
}

fn schema(v: &Value) -> Arc<JsonObject> {
    Arc::new(v.as_object().cloned().unwrap_or_default())
}

fn annotated(
    name: &'static str,
    title: &str,
    description: &str,
    input: &Value,
    a: ToolAnnotations,
) -> Tool {
    Tool::new(name, description.to_owned(), schema(input))
        .with_title(title)
        .with_annotations(a.open_world(false))
}

/// The six built-in tools, with their annotations.
pub(crate) fn definitions() -> Vec<Tool> {
    let key = json!({"type": "string", "pattern": "^[A-Za-z0-9._:-]{8,128}$",
        "description": "8 to 128 of A-Z, a-z, 0-9, '.', '_', ':' and '-'. A retry uses the same key."});
    let plan_in = json!({
        "type": "object",
        "properties": {
            "ops": {
                "type": "array", "minItems": 1,
                "description": "The steps, in the order they run (the host's vocabulary decides the kinds and the most).",
                "items": {
                    "type": "object",
                    "properties": {
                        "op": {"type": "string", "maxLength": 48, "description": "A step kind from the host's vocabulary."},
                        "target": {"type": "string", "maxLength": 64, "description": "What it acts on: an id, or a $handle from an earlier step's `as`."},
                        "args": {"type": "object", "description": "The kind's arguments. String values may be $handles."},
                        "if_version": {"type": "string", "maxLength": 64, "description": "The version of the target you read; a different current version at commit is version_conflict."},
                        "as": {"type": "string", "maxLength": 32, "description": "Binds this step's result to a $handle that later steps may use."},
                        "fences": {"type": "object", "additionalProperties": {"type": "integer", "minimum": 1}, "description": "Fence of each hold you own, by target, for every held target the step writes."}
                    },
                    "required": ["op"],
                    "additionalProperties": false
                }
            },
            "guarantee": {"type": "string", "enum": ["all_or_nothing", "ordered_stop", "compensated"],
                "description": "The guarantee floor. Default: all_or_nothing on an atomic journal, ordered_stop on an ordered one. compensated is not built."}
        },
        "required": ["ops"],
        "additionalProperties": false
    });
    let invoke_in = json!({
        "type": "object",
        "properties": {
            "plan_id": {"type": "string", "pattern": "^pl-[1-9][0-9]{0,17}$", "description": "A plan from plan, single use."},
            "idempotency_key": key,
        },
        "required": ["plan_id", "idempotency_key"],
        "additionalProperties": false
    });
    let query_in = json!({
        "type": "object",
        "properties": {"idempotency_key": key},
        "required": ["idempotency_key"],
        "additionalProperties": false
    });
    let acquire_in = json!({
        "type": "object",
        "properties": {
            "target": {"type": "string", "minLength": 1, "maxLength": 64, "description": "What to hold."},
            "ttl_ms": {"type": "integer", "minimum": 1, "description": "How long to hold it, in milliseconds (the host sets the most)."}
        },
        "required": ["target", "ttl_ms"],
        "additionalProperties": false
    });
    let release_in = json!({
        "type": "object",
        "properties": {"hold_id": {"type": "string", "maxLength": 64, "description": "A hold id (hd-N) you hold."}},
        "required": ["hold_id"],
        "additionalProperties": false
    });
    let none_in = json!({"type": "object", "properties": {}, "additionalProperties": false});
    vec![
        annotated(
            "plan",
            "Plan a change",
            "plan, dry run, check before changing: ops (steps, each op, target, args, if_version) and an optional guarantee floor. Runs the host's validation across the whole list with no effect. If every step would apply or be a no-op you get a plan id (pl-N, single use, yours alone, expires), each step's reads, warnings, and the exact next_call with a suggested idempotency_key. If any step would be refused you get no plan id and isError, with each problem's step, location, typed code and fix.",
            &plan_in,
            ToolAnnotations::new().read_only(true).destructive(false).idempotent(false),
        ),
        annotated(
            "invoke_safe",
            "Commit a plan",
            "Commit a plan under an idempotency_key. The key is checked first: the same key and request again returns the first receipt (mws.replayed true) with no new effect; the same key with another request is idempotency_key_reused. A stale read is version_conflict carrying the current state, never an overwrite. The intent is journaled before the first effect. Returns a write-result/0.1 receipt; isError is true only for a refusal before any effect, which frees the key.",
            &invoke_in,
            ToolAnnotations::new().read_only(false).destructive(true).idempotent(true),
        ),
        annotated(
            "session_query",
            "Look up an idempotency key",
            "What your idempotency_key did: bound false if it was never bound (or was released by a refusal before any effect), else bound true with the stored receipt, or an in_progress receipt for an intent with no outcome. Keys belong to the agent, not the session.",
            &query_in,
            ToolAnnotations::new().read_only(true).destructive(false).idempotent(true),
        ),
        annotated(
            "hold_acquire",
            "Hold a target",
            "Take target for ttl_ms, or renew your own hold on it (same fence). Present the returned fence in a step's fences when you write the target. Another principal's write to a held target is locked; reads are never blocked, and a step that only tightens is never blocked.",
            &acquire_in,
            ToolAnnotations::new().read_only(false).destructive(false).idempotent(false),
        ),
        annotated(
            "hold_release",
            "Release a hold",
            "Give back a hold you own, by its hold_id, so others can write the target again. Releasing a hold that is gone or not yours answers no_such_hold.",
            &release_in,
            ToolAnnotations::new().read_only(false).destructive(true).idempotent(true),
        ),
        annotated(
            "hold_list",
            "List holds",
            "Every live hold: id, target, who holds it, its fence and when it lapses.",
            &none_in,
            ToolAnnotations::new().read_only(true).destructive(false).idempotent(true),
        ),
    ]
}

/// Reads the `ops` of a plan call into engine steps. `ops` items name the
/// kind `op` (S.A.W.'s spelling); `kind` is accepted too.
pub(crate) fn parse_steps(args: &JsonObject) -> Result<Vec<Step>, (String, String)> {
    let bad = |m: String| ("invalid_arguments".to_owned(), m);
    let list = args
        .get("ops")
        .or_else(|| args.get("steps"))
        .and_then(Value::as_array)
        .ok_or_else(|| bad("ops must be an array of steps".into()))?;
    list.iter()
        .enumerate()
        .map(|(i, v)| {
            let mut m: Map<String, Value> = v
                .as_object()
                .cloned()
                .ok_or_else(|| bad(format!("ops[{i}] must be an object")))?;
            if let Some(op) = m.remove("op") {
                m.entry("kind").or_insert(op);
            }
            serde_json::from_value::<Step>(Value::Object(m)).map_err(|e| {
                // The error names a field and a type, never the caller's text.
                bad(format!("ops[{i}] is not a step: {e}"))
            })
        })
        .collect()
}

/// A plan, as the `plan` tool answers.
pub(crate) fn plan_json(p: &PlanRecord) -> Value {
    let pair = |(t, v): &(String, mws_engine::version::Version)| json!({"target": t, "version": v});
    let steps: Vec<Value> = p
        .steps
        .iter()
        .map(|s| {
            json!({
                "index": s.index,
                "op": s.step.kind,
                "target": s.step.target,
                "no_op": s.no_op,
                "reads": s.reads.iter().map(pair).collect::<Vec<_>>(),
                "warnings": s.warnings,
            })
        })
        .collect();
    json!({
        "plan_id": p.id(),
        "guarantee": p.guarantee,
        "expires_ms": p.expires_ms,
        "digest": p.digest,
        "suggested_key": p.suggested_key,
        "steps": steps,
        "warnings": p.warnings,
        "next_call": p.next_call,
    })
}

/// A refused plan: no plan id, every problem with its location and fix.
pub(crate) fn refusal_result(r: &PlanRefusal) -> CallToolResult {
    let problems: Vec<Value> = r
        .problems
        .iter()
        .map(|p| {
            json!({"step": p.step, "at": p.at, "code": p.code, "message": p.message, "fix": p.fix})
        })
        .collect();
    let first = r.problems.first().map_or("", |p| p.message.as_str());
    CallToolResult::structured_error(json!({
        "plan_id": Value::Null,
        "error": {"code": r.code(), "message": first, "problems": problems},
    }))
}

/// A hold, as the hold tools answer.
pub(crate) fn hold_json(h: &Hold) -> Value {
    json!({
        "hold_id": h.id,
        "target": h.target,
        "fence": h.fence,
        "expires_ms": h.expires_ms,
        "holder": {"agent": h.holder.agent, "session": h.holder.session},
    })
}

/// A hold refusal as a tool error.
pub(crate) fn hold_refusal(r: &HoldRefusal) -> CallToolResult {
    match r {
        HoldRefusal::Locked { held_by } => CallToolResult::structured_error(json!({
            "error": {"code": "locked", "message": "another principal holds this target, or your hold lapsed", "held_by": held_by}
        })),
        HoldRefusal::TooMany => tool_error(
            "too_many_holds",
            "you already hold as many targets as allowed; release one first",
        ),
        HoldRefusal::BadTtl => tool_error(
            "invalid_arguments",
            "ttl_ms must be above zero and within the host's limit",
        ),
        HoldRefusal::NoSuchHold => tool_error("no_such_hold", "no such hold, or it is not yours"),
        HoldRefusal::NoSuchTarget => tool_error(
            "no_such_target",
            "the target does not exist or cannot be held",
        ),
        HoldRefusal::Unavailable(_) => tool_error(
            "journal_unavailable",
            "the hold store cannot be read or written; nothing was changed",
        ),
        // `HoldRefusal` is non-exhaustive.
        _ => tool_error("not_permitted", "the hold call was refused"),
    }
}
