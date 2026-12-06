//! The oracle's cases, run through `Engine<SawDomain, MemoryJournal,
//! MemoryHolds>` beside the old path (stage 3 of the switch plan, #538).
//!
//! `oracle_write_path.rs` records what the old path does and pins it in
//! `tests/golden/oracle_*.json`. Those files are the old path's transcripts,
//! so each case here drives the same calls through [`SawEngine`], projects the
//! answers the same way (ids, tokens, hashes and times by order of first
//! appearance; free text cut to the first sentence), and compares with the
//! pinned file **after** the explicit differences below are applied to the
//! pinned side. Any other difference fails the test.
//!
//! Nothing here blesses a golden file: the old path's files are read-only
//! to this test.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use mws_engine::memory_journal::MemoryJournal;
use mws_engine::principal::{Principal, PrincipalSource};
use sawbones_mvp_host::daemon_config::PrincipalMap;
use sawbones_mvp_host::engine::{connection_id, MemoryFacts, SawEngine, SawPrincipals};
use sawbones_mvp_host::engine::{first_after, OpRequest};
use sawbones_mvp_host::journal::Guarantee;
use sawbones_policy::ops::{Lane, OpKind};
use serde_json::{json, Map, Value};

/// What is allowed to differ between the old path's transcript and the
/// engine path's, and how this file applies it to the pinned side. A
/// difference that is not here fails the comparison.
const EXPECTED_DIFFERENCES: &[&str] = &[
    // Stage 5: `plan` names the engine's suggested key (`p-<16 hex>` of the
    // engine's digest, no settled sequence), a failure after a step landed
    // is put back (`not_applied` with code `rolled_back`, not `rolled_back`),
    // and the key view has no `settlement`/`key_released` beyond what the
    // engine journal knows (`live` or `read_at_restart`; never released).
    "stage 5: suggested key, put-back item word, key view",
    // The tool layer, not the engine, writes these (PR 5 keeps them in
    // plan_tool.rs): dropped from the pinned `plan` answers.
    "plan answer: `line`, `view` and `after` are the plan tool's rendering",
    // The engine refuses with one problem per failing step. The old tool also
    // lists the steps that would apply; those are dropped from the pinned side.
    "plan refusal: only the refused steps are listed, not the would_apply ones",
    // The key view's `settlement` (live, read at restart, ...) and
    // `key_released` come from S.A.W.'s journal entry kinds, which the engine's
    // journal does not have (gap 12, the sidecar journal).
    "key view: `outcome.settlement` and `key_released` are not in the engine's journal",
    // `session_query` with no journal: the engine cannot be built without
    // one, so the case (`oracle_no_journal.json`) has no engine counterpart.
    "no journal: not run",
    // Not in any transcript, listed so the receipt diff is complete:
    // the engine's `mws` also holds guarantee, journal, principal and values
    // (S.A.W. keeps them in `saw`), the receipt has an `engine` section, and
    // a direct call's `mws.object` is the plan (`plan`, `pl-N`, `agent/unit`)
    // where S.A.W. names the object (`note`, `nt-N`, `unit`).
    "receipt: extra keys mws.{guarantee,journal,principal,values} and `engine`; direct `object`",
    // Version tokens: the engine path mints none yet; the handle versions it
    // checks come from SawFacts, still the host's ledger. The `saw/` to `mws/`
    // tag change is PR 5's.
    "v:/pv: tokens: none minted on this path yet (normalised to <v#n> anyway)",
    // Restart: the engine settles every intent a restart left open as
    // `unknown` at start, so the targets of those intents are writable again
    // (the old path kept them refused with `outcome_unknown` until the person
    // looked). Not in a transcript: the oracle never restarts.
    "restart: open intents are settled `unknown` at start, so their targets are writable again",
];

// ---- the pinned files ------------------------------------------------------

fn golden(file: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(file);
    let text = fs::read_to_string(&path).expect("the oracle's golden file");
    serde_json::from_str(&text).expect("the golden file is JSON")
}

/// Applies the listed differences to one pinned entry.
fn adapt(entry: &Value) -> Value {
    let mut e = entry.clone();
    let Some(o) = e.as_object_mut() else {
        return e;
    };
    match o.get("view").and_then(Value::as_str) {
        Some("plan") => {
            for k in ["line", "view", "after"] {
                o.remove(k);
            }
        }
        Some("key") => {
            o.remove("key_released");
            if let Some(out) = o.get_mut("outcome").and_then(Value::as_object_mut) {
                out.remove("settlement");
            }
        }
        _ => {}
    }
    if o.get("error") == Some(&json!(true)) {
        if let Some(steps) = o.get_mut("steps").and_then(Value::as_array_mut) {
            steps.retain(|s| s["verdict"] == "refused");
        }
    }
    e
}

fn compare(file: &str, got: Vec<Value>) {
    let want: Vec<Value> = golden(file).as_array().unwrap().iter().map(adapt).collect();
    assert_eq!(
        Value::Array(got.clone()),
        Value::Array(want),
        "{file}: the engine path differs from the old path beyond the listed \
         differences:\n{}\nNow:\n{}",
        EXPECTED_DIFFERENCES.join("\n"),
        serde_json::to_string_pretty(&got).unwrap()
    );
}

// ---- normalising (as in oracle_write_path.rs) -------------------------------

#[derive(Default)]
struct Norm {
    seen: BTreeMap<&'static str, Vec<String>>,
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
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
const INSTRUMENT: &str = "meter";

struct Rig {
    eng: SawEngine<MemoryJournal>,
    facts: Arc<MemoryFacts>,
    principals: SawPrincipals,
    now: u64,
    norm: Norm,
    tape: Vec<Value>,
}

fn principals() -> SawPrincipals {
    SawPrincipals::new(PrincipalMap::new(&[(A1.to_owned(), 1001), (A2.to_owned(), 1002)]).unwrap())
}

impl Rig {
    fn new() -> Rig {
        let facts = Arc::new(MemoryFacts::new());
        facts.enrol(INSTRUMENT);
        Rig::over(MemoryJournal::ordered(), facts, 1)
    }

    /// A run over `journal`: boot number `boot`, so plan ids start above
    /// every earlier run's.
    fn over(journal: MemoryJournal, facts: Arc<MemoryFacts>, boot: i64) -> Rig {
        let eng = SawEngine::new(journal, facts.clone(), first_after(boot, true, 0)).unwrap();
        Rig {
            eng,
            facts,
            principals: principals(),
            now: 1_000,
            norm: Norm::default(),
            tape: Vec::new(),
        }
    }

    fn who(&self, name: &str) -> Principal {
        let uid = if name == A1 { 1001 } else { 1002 };
        self.principals
            .principal(Some(&connection_id(uid)), &Map::new())
            .unwrap()
    }

    fn tick(&mut self) -> u64 {
        self.now += 1;
        self.now
    }

    fn world(&self) -> Value {
        let (holds, notes) = self.eng.world();
        json!({ "holds": holds, "notes": notes })
    }

    fn plan(
        &mut self,
        label: &str,
        who: &str,
        ops: Value,
        floor: Option<&str>,
    ) -> (String, String) {
        let p = self.who(who);
        let ops: Vec<OpRequest> = ops.as_array().unwrap().iter().map(op_of).collect();
        let floor = floor.map(|f| {
            assert_eq!(f, "compensated");
            Guarantee::Compensated
        });
        let now = self.tick();
        let mut e = Map::new();
        e.insert("call".into(), json!(label));
        e.insert("principal".into(), json!(who));
        let mut ids = (String::new(), String::new());
        match self.eng.plan(&p, now, &ops, floor) {
            Err(r) => {
                e.insert("error".into(), json!(true));
                e.insert("code".into(), json!(r.code()));
                let steps: Vec<Value> = r
                    .problems
                    .iter()
                    .filter_map(|p| {
                        p.step
                            .map(|i| json!({ "index": i, "verdict": "refused", "code": p.code }))
                    })
                    .collect();
                e.insert("steps".into(), Value::Array(steps));
            }
            Ok(rec) => {
                e.insert("error".into(), json!(false));
                let lane = rec
                    .steps
                    .iter()
                    .filter_map(|s| OpKind::parse(&s.step.kind))
                    .map(|k| k.declaration().lane)
                    .max()
                    .unwrap_or(Lane::Safe);
                e.insert("lane".into(), json!(lane.word()));
                e.insert("guarantee".into(), json!(rec.guarantee));
                e.insert("valid_s".into(), json!((rec.expires_ms - now) / 1000));
                e.insert("plan_id".into(), json!(self.norm.text(&rec.id())));
                let steps: Vec<Value> = rec
                    .steps
                    .iter()
                    .map(|s| {
                        json!({
                            "index": s.index,
                            "op": s.step.kind,
                            "verdict": if s.no_op { "no_op" } else { "would_apply" },
                        })
                    })
                    .collect();
                e.insert("steps".into(), Value::Array(steps));
                e.insert("next_call_tool".into(), rec.next_call["tool"].clone());
                ids = (
                    rec.id(),
                    rec.next_call["arguments"]["idempotency_key"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                );
            }
        }
        self.tape.push(Value::Object(e));
        ids
    }

    fn invoke(&mut self, label: &str, who: &str, args: Value, full: bool) -> Value {
        let p = self.who(who);
        let key = args["idempotency_key"].as_str().unwrap().to_owned();
        let now = self.tick();
        let reply = if let Some(id) = args.get("plan_id").and_then(Value::as_str) {
            self.eng.commit_plan(&p, now, id, &key)
        } else {
            let op = op_of(&args["ops"][0]);
            self.eng.invoke_direct(&p, now, &op, &key)
        };
        let receipt = reply.receipt.clone().expect("a receipt");
        let mws = &receipt["mws"];
        let mut e = Map::new();
        e.insert("call".into(), json!(label));
        e.insert("principal".into(), json!(who));
        e.insert("error".into(), json!(reply.is_error));
        if !reply.is_error {
            e.insert(
                "line".into(),
                json!(self.norm.text(&first_sentence(&reply.line))),
            );
        }
        for k in ["outcome", "repeat", "code", "replayed", "applied_count"] {
            if !mws[k].is_null() {
                e.insert(k.into(), mws[k].clone());
            }
        }
        if full && !reply.is_error {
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
            e.insert("items".into(), Value::Array(items));
            e.insert("guarantee".into(), receipt["saw"]["guarantee"].clone());
            e.insert("lane".into(), receipt["saw"]["lane"].clone());
            let entry = receipt["saw"]["journal"]["entry"].as_str().unwrap_or("");
            e.insert("journal_entry".into(), json!(self.norm.text(entry)));
        }
        e.insert("world".into(), self.world());
        self.tape.push(Value::Object(e));
        receipt
    }

    fn query_key(&mut self, label: &str, who: &str, key: &str) {
        let p = self.who(who);
        let v = self.eng.query_key(&p, key);
        let mut e = Map::new();
        e.insert("call".into(), json!(label));
        e.insert("principal".into(), json!(who));
        e.insert("error".into(), json!(false));
        e.insert("view".into(), json!("key"));
        e.insert("bound".into(), json!(v.bound));
        if v.bound {
            let intent = json!(v.intent);
            e.insert("intent".into(), self.norm.value(&intent));
            e.insert("settled".into(), json!(v.settled));
            if let Some(o) = &v.outcome {
                let out = json!({ "code": o.code, "handle": o.handle, "word": o.word });
                e.insert("outcome".into(), self.norm.value(&out));
            }
        }
        self.tape.push(Value::Object(e));
    }

    fn finish(self, file: &str) {
        compare(file, self.tape);
    }
}

fn op_of(v: &Value) -> OpRequest {
    OpRequest {
        op: v["op"].as_str().unwrap().to_owned(),
        target: v["target"].as_str().unwrap().to_owned(),
        args: v["args"].as_object().cloned().unwrap_or_default(),
        if_version: v["if_version"].as_str().map(str::to_owned),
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

// ---- the cases (the same calls, in the same order, as the old path's) -------

#[test]
fn engine_plan_apply_replay_reuse_and_key_query() {
    let mut r = Rig::new();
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
}

#[test]
fn engine_direct_ops_stale_version_used_up_plan_and_other_principals_plan() {
    let mut r = Rig::new();
    r.invoke(
        "direct_note",
        A1,
        direct_note("oracle-key-0002", "direct"),
        true,
    );

    // A reading to hang a version on.
    r.facts.set_handle(A1, "rd-1", "v:feedfeedfeedfeed");
    r.invoke(
        "stale_if_version",
        A1,
        json!({ "ops": [{ "op": "timemark.add", "target": "rd-1",
                          "args": { "label": "step_one" }, "if_version": "v:0000" }],
                "idempotency_key": "oracle-key-0003" }),
        false,
    );
    r.query_key("stale_key_is_unbound", A1, "oracle-key-0003");

    // The latch state a plan is bound to moves on: the commit is a conflict,
    // the plan is used up. (The proof that the engine's digest binds it.)
    let (id, _) = r.plan("plan_before_taint", A1, json!([note("later")]), None);
    r.facts.taint(A1, "device");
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
}

#[test]
fn engine_a_hold_blocks_another_principal_until_released() {
    let mut r = Rig::new();
    let acquire = |key: &str| json!({ "ops": [{ "op": "hold.acquire", "target": INSTRUMENT }], "idempotency_key": key });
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
        json!([{ "op": "hold.acquire", "target": INSTRUMENT }]),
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
}

#[test]
fn engine_a_compensated_floor_is_refused() {
    let mut r = Rig::new();
    r.plan(
        "plan_compensated",
        A1,
        json!([note("floor")]),
        Some("compensated"),
    );
    r.finish("oracle_floor.json");
}

#[test]
fn engine_replay_after_a_restart_is_rebuilt_from_the_journal() {
    let args = direct_note("oracle-key-0020", "before the restart");
    let mut a = Rig::new();
    a.invoke("before_restart", A1, args.clone(), true);
    let journal = a.eng.engine().journal().clone();
    let facts = a.facts.clone();
    let tape = std::mem::take(&mut a.tape);
    let norm = std::mem::take(&mut a.norm);
    drop(a);

    let mut b = Rig::over(journal, facts, 2);
    b.norm = norm;
    b.tape = tape;
    b.invoke("replay_after_restart", A1, args.clone(), false);
    b.invoke(
        "replay_with_a_dead_plan_id",
        A1,
        commit("pl-1", "oracle-key-0020"),
        false,
    );
    b.query_key("query_after_restart", A1, "oracle-key-0020");
    b.query_key("query_never_used", A1, "oracle-never-02");
    b.finish("oracle_restart.json");
}

/// The receipt's own shape, key by key, beside what S.A.W. writes today
/// (`oracle_receipt_shape.json`). The engine's `mws` also holds `guarantee`,
/// `journal`, `principal` and `values`, and the receipt has an `engine`
/// section; with those taken away the key sets are the old path's.
#[test]
fn engine_receipt_key_shape_is_the_old_shape_plus_the_listed_keys() {
    let mut r = Rig::new();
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
    const ENGINE_ONLY: [&str; 4] = ["guarantee", "journal", "principal", "values"];
    let keys = |v: &Value, drop: &[&str]| -> Value {
        let mut k: Vec<&String> = v
            .as_object()
            .unwrap()
            .keys()
            .filter(|k| !drop.contains(&k.as_str()))
            .collect();
        k.sort();
        json!(k)
    };
    let shape = |rc: &Value| {
        assert_eq!(keys(rc, &[]), json!(["engine", "mws", "saw"]));
        json!({
            "mws": keys(&rc["mws"], &ENGINE_ONLY),
            "mws.object": keys(&rc["mws"]["object"], &[]),
            "saw": keys(&rc["saw"], &[]),
            "shape": rc["mws"]["shape"],
        })
    };
    let mut journal = Map::new();
    journal.insert("saw.journal".into(), keys(&applied["saw"]["journal"], &[]));
    let got = json!({
        "applied": shape(&applied),
        "applied_journal": Value::Object(journal),
        "replayed": shape(&replayed),
        "refused": shape(&refused),
    });
    assert_eq!(got, golden("oracle_receipt_shape.json"));
    // What the engine adds to `mws` is there, and a refusal has no journal.
    for k in ENGINE_ONLY {
        assert!(applied["mws"].get(k).is_some(), "{k}");
    }
    assert!(refused["mws"].get("journal").is_none());
}

/// Every golden file of the old path has a case here, or a listed reason.
#[test]
fn every_oracle_file_is_accounted_for() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let mut have: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.starts_with("oracle_") && n.ends_with(".json"))
        .collect();
    have.sort();
    assert_eq!(
        have,
        [
            "oracle_apply_replay_reuse.json",
            "oracle_direct_stale_used_up_other.json",
            "oracle_floor.json",
            "oracle_holds.json",
            // Listed difference: no engine without a journal.
            "oracle_no_journal.json",
            "oracle_receipt_shape.json",
            "oracle_restart.json",
        ]
    );
}
