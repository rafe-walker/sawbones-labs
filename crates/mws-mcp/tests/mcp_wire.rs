//! Drives the server over an in-process duplex transport, speaking raw
//! line-delimited JSON-RPC as a client would over stdio.

#[path = "../examples/tiny_tracker/tracker.rs"]
mod tracker;

use mws_mcp::MwsServer;
use rmcp::ServiceExt;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{
    duplex, split, AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf,
};

struct Client {
    r: BufReader<ReadHalf<DuplexStream>>,
    w: WriteHalf<DuplexStream>,
    next: u64,
    clock: Arc<AtomicU64>,
}

impl Client {
    async fn send(&mut self, v: &Value) {
        let mut line = v.to_string();
        line.push('\n');
        self.w.write_all(line.as_bytes()).await.unwrap();
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        loop {
            let mut line = String::new();
            let n = tokio::time::timeout(Duration::from_secs(10), self.r.read_line(&mut line))
                .await
                .expect("the server answers within 10 s")
                .unwrap();
            assert!(n > 0, "the server closed the stream");
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["id"] == json!(id) {
                return v;
            }
        }
    }

    /// Calls a tool as `agent`/`session`; returns `(isError, structuredContent)`.
    async fn tool(&mut self, who: Option<(&str, &str)>, name: &str, args: Value) -> (bool, Value) {
        let mut params = json!({"name": name, "arguments": args});
        if let Some((agent, session)) = who {
            params["_meta"] = json!({"io.mws/principal": {"agent": agent, "session": session}});
        }
        let resp = self.request("tools/call", params).await;
        let res = &resp["result"];
        assert!(res.is_object(), "a domain answer is a result: {resp}");
        (
            res["isError"].as_bool().unwrap_or(false),
            res["structuredContent"].clone(),
        )
    }

    fn set_clock(&self, ms: u64) {
        self.clock.store(ms, Ordering::SeqCst);
    }
}

/// A server on one end of a duplex pipe, initialized, with a manual clock.
async fn start() -> Client {
    let (client_end, server_end) = duplex(1 << 16);
    let (engine, items) = tracker::engine();
    let clock = Arc::new(AtomicU64::new(1_000));
    let c = clock.clone();
    let server = MwsServer::new(engine)
        .with_clock(move || c.load(Ordering::SeqCst))
        .with_tool(tracker::ItemGet(items))
        .unwrap();
    tokio::spawn(async move {
        let running = server.serve(server_end).await.unwrap();
        running.waiting().await.unwrap();
    });
    let (r, w) = split(client_end);
    let mut client = Client {
        r: BufReader::new(r),
        w,
        next: 0,
        clock,
    };
    let init = client
        .request(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "test-client", "version": "0.0.1"}
            }),
        )
        .await;
    assert!(
        init["result"]["capabilities"]["tools"].is_object(),
        "{init}"
    );
    client
        .send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .await;
    client
}

const A: Option<(&str, &str)> = Some(("agent-a", "s1"));
const B: Option<(&str, &str)> = Some(("agent-b", "s1"));

fn update(target: &str, title: &str) -> Value {
    json!({"op": "item.update", "target": target, "args": {"title": title}})
}

#[tokio::test(flavor = "current_thread")]
async fn initialize_then_list_tools() {
    let mut c = start().await;
    let resp = c.request("tools/list", json!({})).await;
    let tools = resp["result"]["tools"].as_array().unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "hold_acquire",
            "hold_list",
            "hold_release",
            "invoke_safe",
            "item_get",
            "plan",
            "session_query"
        ]
    );
    let by = |n: &str| tools.iter().find(|t| t["name"] == n).unwrap();
    assert_eq!(by("plan")["annotations"]["readOnlyHint"], true);
    assert_eq!(by("invoke_safe")["annotations"]["readOnlyHint"], false);
    assert_eq!(by("invoke_safe")["annotations"]["destructiveHint"], true);
    assert_eq!(by("invoke_safe")["annotations"]["idempotentHint"], true);
    assert_eq!(
        by("invoke_safe")["inputSchema"]["required"],
        json!(["plan_id", "idempotency_key"])
    );
    assert_eq!(by("item_get")["annotations"]["readOnlyHint"], true);
}

#[tokio::test(flavor = "current_thread")]
async fn plan_then_invoke_safe_applies_and_replays() {
    let mut c = start().await;
    let (err, plan) = c
        .tool(
            A,
            "plan",
            json!({"ops": [
                {"op": "item.create", "as": "$e1", "args": {"title": "Epic"}},
                {"op": "item.create", "args": {"title": "Child", "parent": "$e1"}},
                update("T-1", "renamed"),
            ]}),
        )
        .await;
    assert!(!err, "{plan}");
    let plan_id = plan["plan_id"].as_str().unwrap().to_owned();
    let key = plan["suggested_key"].as_str().unwrap().to_owned();
    assert_eq!(plan["next_call"]["tool"], "invoke_safe");
    assert_eq!(plan["guarantee"], "all_or_nothing");

    let args = json!({"plan_id": plan_id, "idempotency_key": key});
    let (err, receipt) = c.tool(A, "invoke_safe", args.clone()).await;
    assert!(!err, "{receipt}");
    assert_eq!(receipt["mws"]["outcome"], "applied", "{receipt}");
    assert_eq!(receipt["mws"]["applied_count"], 3);
    assert_eq!(receipt["mws"]["handles"]["$e1"], "T-3");

    let (_, item) = c.tool(A, "item_get", json!({"id": "T-1"})).await;
    assert_eq!(item["title"], "renamed");
    let (_, child) = c.tool(A, "item_get", json!({"id": "T-4"})).await;
    assert_eq!(child["parent"], "T-3");

    // The same key and request again: the first receipt, no new effect.
    c.set_clock(2_000);
    let (err, again) = c.tool(A, "invoke_safe", args).await;
    assert!(!err, "{again}");
    assert_eq!(again["mws"]["replayed"], true, "{again}");
    assert_eq!(again["mws"]["outcome"], "applied");
    let (_, after) = c.tool(A, "item_get", json!({"id": "T-5"})).await;
    assert_eq!(
        after["error"]["code"], "no_such_item",
        "no item was made twice"
    );

    // session_query: bound for the agent, even under a new session label.
    let q = json!({"idempotency_key": key});
    let (err, bound) = c
        .tool(Some(("agent-a", "s2")), "session_query", q.clone())
        .await;
    assert!(!err);
    assert_eq!(bound["bound"], true, "{bound}");
    assert_eq!(bound["receipt"]["mws"]["outcome"], "applied");
    let (_, other) = c.tool(B, "session_query", q).await;
    assert_eq!(other["bound"], false);
}

#[tokio::test(flavor = "current_thread")]
async fn a_stale_plan_is_a_version_conflict() {
    let mut c = start().await;
    let (_, mine) = c
        .tool(A, "plan", json!({"ops": [update("T-1", "mine")]}))
        .await;
    let (_, theirs) = c
        .tool(B, "plan", json!({"ops": [update("T-1", "theirs")]}))
        .await;
    let (err, r) = c
        .tool(
            B,
            "invoke_safe",
            json!({"plan_id": theirs["plan_id"], "idempotency_key": theirs["suggested_key"]}),
        )
        .await;
    assert!(!err, "{r}");
    assert_eq!(r["mws"]["outcome"], "applied");

    let (err, r) = c
        .tool(
            A,
            "invoke_safe",
            json!({"plan_id": mine["plan_id"], "idempotency_key": mine["suggested_key"]}),
        )
        .await;
    assert!(err, "a refusal before any effect is isError: {r}");
    assert_eq!(r["engine"]["refusal"]["code"], "version_conflict", "{r}");
    assert_eq!(r["mws"]["outcome"], "not_applied");
    let (_, item) = c.tool(A, "item_get", json!({"id": "T-1"})).await;
    assert_eq!(item["title"], "theirs", "nothing was overwritten");
}

#[tokio::test(flavor = "current_thread")]
async fn a_hold_blocks_another_principal() {
    let mut c = start().await;
    let (err, hold) = c
        .tool(
            A,
            "hold_acquire",
            json!({"target": "T-1", "ttl_ms": 60_000}),
        )
        .await;
    assert!(!err, "{hold}");
    assert_eq!(hold["target"], "T-1");
    let (_, listed) = c.tool(B, "hold_list", json!({})).await;
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["holds"][0]["holder"]["agent"], "agent-a");
    assert!(listed["holds"][0].get("fence").is_none(), "{listed}");
    assert!(listed["holds"][0].get("hold_id").is_none(), "{listed}");

    // B cannot take it, nor write it.
    let (err, refused) = c
        .tool(B, "hold_acquire", json!({"target": "T-1", "ttl_ms": 1_000}))
        .await;
    assert!(err);
    assert_eq!(refused["error"]["code"], "locked");
    assert_eq!(refused["error"]["held_by"], "agent-a");
    let (_, plan) = c
        .tool(B, "plan", json!({"ops": [update("T-1", "b was here")]}))
        .await;
    let commit = json!({"plan_id": plan["plan_id"], "idempotency_key": plan["suggested_key"]});
    let (err, r) = c.tool(B, "invoke_safe", commit).await;
    assert!(err, "{r}");
    assert_eq!(r["engine"]["refusal"]["code"], "locked", "{r}");

    // The holder writes with its fence; B cannot release A's hold.
    let mut op = update("T-1", "a was here");
    op["fences"] = json!({"T-1": hold["fence"]});
    let (_, plan) = c.tool(A, "plan", json!({"ops": [op]})).await;
    let commit = json!({"plan_id": plan["plan_id"], "idempotency_key": plan["suggested_key"]});
    let (err, r) = c.tool(A, "invoke_safe", commit).await;
    assert!(!err, "{r}");
    let (err, r) = c
        .tool(B, "hold_release", json!({"hold_id": hold["hold_id"]}))
        .await;
    assert!(err);
    assert_eq!(r["error"]["code"], "no_such_hold");
    let (err, r) = c
        .tool(A, "hold_release", json!({"hold_id": hold["hold_id"]}))
        .await;
    assert!(!err, "{r}");
}

#[tokio::test(flavor = "current_thread")]
async fn refusals_are_tool_results_with_codes() {
    let mut c = start().await;
    // No identity.
    let (err, r) = c
        .tool(None, "plan", json!({"ops": [update("T-1", "x")]}))
        .await;
    assert!(err);
    assert_eq!(r["error"]["code"], "principal_required");
    // A refused plan has no plan id and lists its problems.
    let (err, r) = c
        .tool(
            A,
            "plan",
            json!({"ops": [{"op": "item.explode", "target": "T-1"}]}),
        )
        .await;
    assert!(err);
    assert!(r["plan_id"].is_null());
    assert_eq!(r["error"]["code"], "not_in_vocabulary");
    assert_eq!(r["error"]["problems"][0]["step"], 0);
    // Bad arguments.
    let (err, r) = c.tool(A, "plan", json!({"ops": "nope"})).await;
    assert!(err);
    assert_eq!(r["error"]["code"], "invalid_arguments");
    // An unknown tool is a protocol error.
    let resp = c
        .request(
            "tools/call",
            json!({"name": "no_such_tool", "arguments": {}}),
        )
        .await;
    assert!(resp["error"].is_object(), "{resp}");
}
