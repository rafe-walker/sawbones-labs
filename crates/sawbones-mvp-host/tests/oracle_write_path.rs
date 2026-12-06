//! The oracle for the S.A.W.'s write path (stage 1 of the plan to put the
//! write path on `mws-engine`). Tests only.
//!
//! These tests drive `plan`, `invoke_safe` and `session_query` through the
//! same entry point the daemon uses (`Bench::call_tool_result_as`, a simulated
//! unit, the engine's file journal in a scratch directory) and record what comes back as
//! a normalised transcript. The transcripts are pinned in
//! `tests/golden/oracle_*.json`. A later change that moves the write path
//! must leave them as they are, or list each difference in its pull request.
//!
//! What is recorded is a projection, not the raw result: ids (`pl-N`, `jr-N`,
//! `hd-N`, `nt-N`), version tokens, hashes and times are replaced by their
//! order of first appearance, and free text is cut to the first sentence.
//! The golden files compare as parsed JSON, so their layout is free.
//! Rewrite them with `SAWBONES_BLESS=1 cargo test -p sawbones-mvp-host
//! --test oracle_write_path` and review the diff, as for `golden.rs`.
//!
//! Not reachable from outside the crate, so not here: an expired plan (the
//! planner's clock is a private `Instant`) and an `ordered_stop` partial (it
//! needs a step to fail after an earlier one landed). Both stay covered by the
//! tests of the engine path (`src/engine/tests.rs`).

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use sawbones_mcp::store::Store;
use sawbones_mcp::{Latch as _, ToolResult};
use sawbones_mvp_host::engine::startup;
use sawbones_mvp_host::latch::HostLatch;
use sawbones_mvp_host::peer::current_uid;
use sawbones_mvp_host::sim::SimWorld;
use sawbones_mvp_host::tools::Snapshot;
use sawbones_mvp_host::Bench;
use sawbones_reading::UtcNanos;
use sawbones_supervisor::Origin;

// ---- the golden files ------------------------------------------------------

fn check(file: &str, got: &Value) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(file);
    if std::env::var_os("SAWBONES_BLESS").is_some() {
        let mut text = serde_json::to_string_pretty(got).unwrap();
        text.push('\n');
        fs::write(&path, text).unwrap();
    }
    let want = fs::read_to_string(&path).expect("golden file; bless it");
    let want: Value = serde_json::from_str(&want).expect("the golden file is JSON");
    assert_eq!(
        got,
        &want,
        "{file} changed: review, then bless. Now:\n{}",
        serde_json::to_string_pretty(got).unwrap()
    );
}

// ---- normalising ------------------------------------------------------------

/// Replaces every volatile word by `<kind#n>`, `n` counting the kind's
/// distinct values in order of first appearance within one test.
#[derive(Default)]
struct Norm {
    seen: BTreeMap<&'static str, Vec<String>>,
}

impl Norm {
    fn word(&mut self, core: &str) -> Option<String> {
        let kind = if let Some(rest) = core.strip_prefix("pl-") {
            digits(rest).then_some("pl")
        } else if let Some(rest) = core.strip_prefix("jr-") {
            digits(rest).then_some("jr")
        } else if let Some(rest) = core.strip_prefix("hd-") {
            digits(rest).then_some("hd")
        } else if let Some(rest) = core.strip_prefix("nt-") {
            digits(rest).then_some("nt")
        } else if core.starts_with("v:") || core.starts_with("pv:") {
            Some("v")
        } else if core.len() == 64 && core.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some("<sha256>".to_owned());
        } else {
            None
        }?;
        let list = self.seen.entry(kind).or_default();
        let at = list.iter().position(|w| w == core).unwrap_or_else(|| {
            list.push(core.to_owned());
            list.len() - 1
        });
        Some(format!("<{kind}#{}>", at + 1))
    }

    fn text(&mut self, s: &str) -> String {
        let is_word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.');
        let mut out = String::new();
        let mut run = String::new();
        let flush = |run: &mut String, out: &mut String, this: &mut Norm| {
            if run.is_empty() {
                return;
            }
            let core = run.trim_end_matches('.').to_owned();
            let tail = &run[core.len()..];
            match this.word(&core) {
                Some(n) => out.push_str(&n),
                None => out.push_str(&core),
            }
            out.push_str(tail);
            run.clear();
        };
        for c in s.chars() {
            if is_word(c) {
                run.push(c);
            } else {
                flush(&mut run, &mut out, self);
                out.push(c);
            }
        }
        flush(&mut run, &mut out, self);
        out
    }

    fn value(&mut self, v: &Value) -> Value {
        match v {
            Value::String(s) => Value::String(self.text(s)),
            Value::Array(a) => Value::Array(a.iter().map(|x| self.value(x)).collect()),
            Value::Object(o) => Value::Object(
                o.iter()
                    .map(|(k, x)| (k.clone(), self.value(x)))
                    .collect::<Map<_, _>>(),
            ),
            other => other.clone(),
        }
    }
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// The first sentence of a receipt line, with the replay's time scrubbed.
fn first_sentence(line: &str) -> String {
    let mut line = line.to_owned();
    if let (Some(a), Some(b)) = (line.find("ran at "), line.find("; no new effect")) {
        if a + 7 <= b {
            line.replace_range(a + 7..b, "<time>");
        }
    }
    match line.find(". ") {
        Some(i) => line[..i].to_owned(),
        None => line,
    }
}

// ---- the rig ----------------------------------------------------------------

const A1: &str = "agent-1";
const A2: &str = "agent-2";

struct Rig {
    bench: Bench,
    latches: BTreeMap<String, HostLatch>,
    stores: BTreeMap<String, Store<Snapshot>>,
    instrument: String,
    norm: Norm,
    tape: Vec<Value>,
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("saw-oracle-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn bench() -> Bench {
    Bench::sim_seeded(SimWorld::new().unwrap(), UtcNanos::from_unix_nanos(5)).unwrap()
}

impl Rig {
    /// A unit with an intent journal in `dir`.
    fn open(dir: &Path) -> Rig {
        let mut bench = bench();
        let state = startup::start(dir, current_uid(), 0, 0);
        assert!(
            state.is_ready(),
            "{}",
            state.orient_line().unwrap_or_default()
        );
        bench.set_engine_journal(state);
        Rig::with(bench)
    }

    /// A unit with no journal.
    fn without_journal() -> Rig {
        Rig::with(bench())
    }

    fn with(bench: Bench) -> Rig {
        let instrument = bench.host().slots()[0].id().as_str().to_owned();
        Rig {
            bench,
            latches: BTreeMap::new(),
            stores: BTreeMap::new(),
            instrument,
            norm: Norm::default(),
            tape: Vec::new(),
        }
    }

    fn call(&mut self, who: &str, tool: &str, args: Value) -> ToolResult {
        let latch = self.latches.entry(who.to_owned()).or_default();
        let store = self.stores.entry(who.to_owned()).or_default();
        self.bench
            .call_tool_result_as(who, latch, store, tool, args)
    }

    fn world(&self) -> Value {
        let lane = self.bench.safe_lane();
        json!({ "holds": lane.holds().list().len(), "notes": lane.notes().notes().len() })
    }

    fn saw(r: &ToolResult) -> Value {
        r.structured.clone().expect("a structured half")["saw"].clone()
    }

    /// `plan`, recorded. Returns the plan id and the suggested key, if any.
    fn plan(
        &mut self,
        label: &str,
        who: &str,
        ops: Value,
        floor: Option<&str>,
    ) -> (String, String) {
        let mut args = json!({ "ops": ops });
        if let Some(f) = floor {
            args["guarantee"] = json!(f);
        }
        let r = self.call(who, "plan", args);
        let saw = Rig::saw(&r);
        let mut p = Map::new();
        p.insert("call".into(), json!(label));
        p.insert("principal".into(), json!(who));
        p.insert("error".into(), json!(r.is_error));
        let mut ids = (String::new(), String::new());
        if r.is_error {
            p.insert("code".into(), saw["error"]["code"].clone());
            let steps: Vec<Value> = saw["steps"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| json!({ "index": s["index"], "verdict": s["verdict"], "code": s["code"] }))
                .collect();
            p.insert("steps".into(), Value::Array(steps));
        } else {
            let first = r.text.lines().next().unwrap();
            p.insert("line".into(), json!(self.norm.text(first)));
            for k in ["view", "lane", "guarantee", "valid_s", "after"] {
                p.insert(k.into(), saw[k].clone());
            }
            p.insert(
                "plan_id".into(),
                json!(self.norm.text(saw["plan_id"].as_str().unwrap())),
            );
            let steps: Vec<Value> = saw["steps"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| json!({ "index": s["index"], "op": s["op"], "verdict": s["verdict"] }))
                .collect();
            p.insert("steps".into(), Value::Array(steps));
            p.insert("next_call_tool".into(), saw["next_call"]["tool"].clone());
            ids = (
                saw["plan_id"].as_str().unwrap().to_owned(),
                saw["next_call"]["arguments"]["idempotency_key"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
        }
        self.tape.push(Value::Object(p));
        ids
    }

    /// `invoke_safe`, recorded. `full` adds the receipt's items, guarantee,
    /// lane and journal entry. Returns the raw receipt.
    fn invoke(&mut self, label: &str, who: &str, args: Value, full: bool) -> Value {
        let r = self.call(who, "invoke_safe", args);
        let mut lines = r.text.lines();
        let line = lines.next().unwrap_or("").to_owned();
        let receipt: Value = lines
            .next()
            .and_then(|l| serde_json::from_str(l).ok())
            .unwrap_or(Value::Null);
        let mws = &receipt["mws"];
        let mut p = Map::new();
        p.insert("call".into(), json!(label));
        p.insert("principal".into(), json!(who));
        p.insert("error".into(), json!(r.is_error));
        if !r.is_error {
            p.insert("line".into(), json!(self.norm.text(&first_sentence(&line))));
        }
        for k in ["outcome", "repeat", "code", "replayed", "applied_count"] {
            if !mws[k].is_null() {
                p.insert(k.into(), mws[k].clone());
            }
        }
        if full && !r.is_error {
            let items: Vec<Value> = mws["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| {
                    let mut m = Map::new();
                    m.insert("step".into(), i["step"].clone());
                    m.insert("outcome".into(), i["outcome"].clone());
                    if !i["code"].is_null() {
                        m.insert("code".into(), i["code"].clone());
                    }
                    Value::Object(m)
                })
                .collect();
            p.insert("items".into(), Value::Array(items));
            p.insert("guarantee".into(), receipt["saw"]["guarantee"].clone());
            p.insert("lane".into(), receipt["saw"]["lane"].clone());
            let entry = receipt["saw"]["journal"]["entry"].as_str().unwrap_or("");
            p.insert("journal_entry".into(), json!(self.norm.text(entry)));
        }
        p.insert("world".into(), self.world());
        self.tape.push(Value::Object(p));
        receipt
    }

    /// `session_query {idempotency_key}`, recorded.
    fn query_key(&mut self, label: &str, who: &str, key: &str) {
        let r = self.call(who, "session_query", json!({ "idempotency_key": key }));
        let saw = Rig::saw(&r);
        let mut p = Map::new();
        p.insert("call".into(), json!(label));
        p.insert("principal".into(), json!(who));
        p.insert("error".into(), json!(r.is_error));
        if r.is_error {
            p.insert("code".into(), saw["error"]["code"].clone());
        } else {
            for k in [
                "view",
                "bound",
                "intent",
                "settled",
                "outcome",
                "key_released",
            ] {
                if !saw[k].is_null() {
                    p.insert(k.into(), self.norm.value(&saw[k]));
                }
            }
        }
        self.tape.push(Value::Object(p));
    }

    fn finish(self, file: &str) {
        check(file, &Value::Array(self.tape));
    }
}

fn note(text: &str) -> Value {
    json!({ "op": "note.add", "target": "unit", "args": { "text": text } })
}

fn direct_note(key: &str, text: &str) -> Value {
    json!({ "ops": [note(text)], "idempotency_key": key })
}

fn commit(plan_id: &str, key: &str) -> Value {
    json!({ "plan_id": plan_id, "idempotency_key": key })
}

// ---- the cases --------------------------------------------------------------

/// plan, then `invoke_safe` applied; the same key again; the same key with
/// another request; `session_query` of the key, bound and unbound.
#[test]
fn oracle_plan_apply_replay_reuse_and_key_query() {
    let dir = scratch("apply");
    let mut r = Rig::open(&dir);
    let (id, _suggested) = r.plan("plan_note", A1, json!([note("oracle one")]), None);
    r.invoke("commit_plan", A1, commit(&id, "oracle-key-0001"), true);
    r.invoke("replay_same_key", A1, commit(&id, "oracle-key-0001"), true);
    r.invoke(
        "same_key_other_request",
        A1,
        direct_note("oracle-key-0001", "oracle two"),
        false,
    );
    r.query_key("query_bound", A1, "oracle-key-0001");
    r.query_key("query_unbound", A1, "oracle-never-01");
    r.query_key("query_other_principal", A2, "oracle-key-0001");
    r.finish("oracle_apply_replay_reuse.json");
    let _ = fs::remove_dir_all(&dir);
}

/// A direct `ops` call; a stale `if_version`; a plan used up by a change to
/// what it relied on; a plan of another principal.
#[test]
fn oracle_direct_ops_stale_version_used_up_plan_and_other_principals_plan() {
    let dir = scratch("direct");
    let mut r = Rig::open(&dir);
    r.invoke(
        "direct_note",
        A1,
        direct_note("oracle-key-0002", "direct"),
        true,
    );

    // A reading to hang a version on.
    let inst = r.instrument.clone();
    let read = r.call(A1, "read", json!({ "instrument": inst }));
    assert!(!read.is_error, "{}", read.text);
    let handle = Rig::saw(&read)["handle"].as_str().unwrap().to_owned();
    r.invoke(
        "stale_if_version",
        A1,
        json!({ "ops": [{ "op": "timemark.add", "target": handle,
                          "args": { "label": "step_one" }, "if_version": "v:0000" }],
                "idempotency_key": "oracle-key-0003" }),
        false,
    );
    r.query_key("stale_key_is_unbound", A1, "oracle-key-0003");

    // The latch state a plan is bound to moves on: the commit is a conflict,
    // the plan is used up.
    let (id, _) = r.plan("plan_before_taint", A1, json!([note("later")]), None);
    r.latches.get_mut(A1).unwrap().taint(Origin::Device);
    r.invoke(
        "commit_after_taint",
        A1,
        commit(&id, "oracle-key-0004"),
        false,
    );
    r.invoke(
        "commit_used_up_plan",
        A1,
        commit(&id, "oracle-key-0005"),
        false,
    );

    // Another principal cannot commit the plan; its owner still can.
    let (id, _) = r.plan("plan_for_agent_1", A1, json!([note("mine")]), None);
    r.invoke(
        "other_principal_commit",
        A2,
        commit(&id, "oracle-key-0006"),
        false,
    );
    r.invoke("owner_commit", A1, commit(&id, "oracle-key-0007"), true);
    r.finish("oracle_direct_stale_used_up_other.json");
    let _ = fs::remove_dir_all(&dir);
}

/// A hold blocks another principal's hold, as a direct call and as a plan,
/// until its holder lets go; and a hold that does not exist.
#[test]
fn oracle_a_hold_blocks_another_principal_until_released() {
    let dir = scratch("holds");
    let mut r = Rig::open(&dir);
    let inst = r.instrument.clone();
    let acquire = |key: &str| json!({ "ops": [{ "op": "hold.acquire", "target": inst }], "idempotency_key": key });
    let first = r.invoke("agent_1_acquires", A1, acquire("oracle-key-0010"), false);
    let hold = first["mws"]["items"][0]["id"].as_str().unwrap().to_owned();
    r.invoke(
        "agent_2_acquires_held",
        A2,
        acquire("oracle-key-0011"),
        false,
    );
    r.plan(
        "agent_2_plans_held",
        A2,
        json!([{ "op": "hold.acquire", "target": inst }]),
        None,
    );
    r.plan(
        "plan_release_of_no_hold",
        A1,
        json!([{ "op": "hold.release", "target": "hd-99" }]),
        None,
    );
    r.invoke(
        "agent_1_releases",
        A1,
        json!({ "ops": [{ "op": "hold.release", "target": hold }],
                "idempotency_key": "oracle-key-0012" }),
        false,
    );
    r.invoke(
        "agent_2_acquires_free",
        A2,
        acquire("oracle-key-0013"),
        false,
    );
    r.finish("oracle_holds.json");
    let _ = fs::remove_dir_all(&dir);
}

/// A plan with a guarantee floor the S.A.W. cannot meet (`compensated` is not
/// built) is refused and gets no plan id.
#[test]
fn oracle_a_compensated_floor_is_refused() {
    let dir = scratch("floor");
    let mut r = Rig::open(&dir);
    r.plan(
        "plan_compensated",
        A1,
        json!([note("floor")]),
        Some("compensated"),
    );
    r.finish("oracle_floor.json");
    let _ = fs::remove_dir_all(&dir);
}

/// A restart keeps the journal and forgets the rest: the key replays, also
/// when the plan id died with the process, and the note log is empty again.
#[test]
fn oracle_replay_after_a_restart_is_rebuilt_from_the_journal() {
    let dir = scratch("restart");
    let args = direct_note("oracle-key-0020", "before the restart");
    let mut a = Rig::open(&dir);
    a.invoke("before_restart", A1, args.clone(), true);
    let mut tape = std::mem::take(&mut a.tape);
    let norm = std::mem::take(&mut a.norm);
    drop(a);

    let mut b = Rig::open(&dir);
    b.norm = norm;
    b.tape = std::mem::take(&mut tape);
    b.invoke("replay_after_restart", A1, args, false);
    b.invoke(
        "replay_with_a_dead_plan_id",
        A1,
        commit("pl-1", "oracle-key-0020"),
        false,
    );
    b.query_key("query_after_restart", A1, "oracle-key-0020");
    b.query_key("query_never_used", A1, "oracle-never-02");
    b.finish("oracle_restart.json");
    let _ = fs::remove_dir_all(&dir);
}

/// With no journal (stdio and simulated modes) a key cannot be looked up.
#[test]
fn oracle_session_query_by_key_without_a_journal() {
    let mut r = Rig::without_journal();
    r.query_key("query_no_journal", A1, "oracle-key-0030");
    r.finish("oracle_no_journal.json");
}

/// The receipt's own shape, key by key: what S.A.W. writes today, to be set
/// beside `mws_engine::receipt` when the engine is wired in (the plan's gap
/// 22 decides where `lane` and `operation` live). Sorted key names only; the
/// values are pinned by the cases above.
#[test]
fn oracle_receipt_key_shape() {
    let dir = scratch("shape");
    let mut r = Rig::open(&dir);
    let applied = r.invoke(
        "applied",
        A1,
        direct_note("oracle-key-0040", "shape"),
        false,
    );
    let replayed = r.invoke(
        "replayed",
        A1,
        direct_note("oracle-key-0040", "shape"),
        false,
    );
    let refused = r.invoke(
        "refused",
        A1,
        direct_note("oracle-key-0040", "another request"),
        false,
    );
    // The engine's `mws` also holds these (S.A.W. kept them in `saw`): a
    // listed difference in `oracle_engine.rs`. With them taken away the key
    // sets are the old path's.
    const ENGINE_ONLY: [&str; 4] = ["guarantee", "journal", "principal", "values"];
    let keys_without = |v: &Value, drop: &[&str]| -> Value {
        let mut k: Vec<&String> = v
            .as_object()
            .unwrap()
            .keys()
            .filter(|k| !drop.contains(&k.as_str()))
            .collect();
        k.sort();
        json!(k)
    };
    let keys = |v: &Value| keys_without(v, &[]);
    let shape = |rc: &Value| {
        json!({
            "mws": keys_without(&rc["mws"], &ENGINE_ONLY),
            "mws.object": keys(&rc["mws"]["object"]),
            "saw": keys(&rc["saw"]),
            "shape": rc["mws"]["shape"],
        })
    };
    let mut journal = Map::new();
    journal.insert("saw.journal".into(), keys(&applied["saw"]["journal"]));
    check(
        "oracle_receipt_shape.json",
        &json!({
            "applied": shape(&applied),
            "applied_journal": Value::Object(journal),
            "replayed": shape(&replayed),
            "refused": shape(&refused),
        }),
    );
    // What the engine adds to `mws` is there, and a refusal has no journal.
    for k in ENGINE_ONLY {
        assert!(applied["mws"].get(k).is_some(), "{k}");
    }
    assert!(refused["mws"].get("journal").is_none());
    let _ = fs::remove_dir_all(&dir);
}
