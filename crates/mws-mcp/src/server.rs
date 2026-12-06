//! The server: an [`Engine`] behind a lock, served as MCP tools.

use crate::clock::{Clock, MonotonicClock};
use crate::wire::{self, tool_error, tool_ok, TOOL_NAMES};
use mws_engine::domain::{Ctx, Domain};
use mws_engine::engine::Engine;
use mws_engine::hold::HoldStore;
use mws_engine::journal::{Journal, Mode};
use mws_engine::principal::{Principal, PrincipalSource, SelfAsserted};
use mws_engine::receipt::Guarantee;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, Implementation, JsonObject,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler};
use serde_json::{json, Value};
use std::sync::{Mutex, MutexGuard};

/// What a host's own tool sees when it is called: the engine, locked for the
/// call, the caller and the time.
#[non_exhaustive]
pub struct ToolCx<'a, D: Domain, J: Journal, H: HoldStore> {
    /// The engine, locked for this call.
    pub engine: &'a mut Engine<D, J, H>,
    /// The caller, from the server's [`PrincipalSource`].
    pub principal: &'a Principal,
    /// Milliseconds on the server's clock, read once for this call.
    pub now_ms: u64,
}

/// A domain-specific tool the host serves beside the built-in ones (reads,
/// say: `item_get`). It runs under the same lock, principal and clock as
/// the built-in tools. Writes should still go through `plan` and
/// `invoke_safe`.
pub trait HostTool<D: Domain, J: Journal, H: HoldStore>: Send + Sync + 'static {
    /// The tool's name, schema and annotations. The name must not be one of
    /// [`TOOL_NAMES`] or another host tool's.
    fn definition(&self) -> Tool;

    /// Runs the tool. Use [`tool_ok`] and [`tool_error`] for the result.
    fn call(&self, cx: ToolCx<'_, D, J, H>, arguments: JsonObject) -> CallToolResult;
}

/// A host tool's name is taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateTool(pub String);

impl std::fmt::Display for DuplicateTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "a tool named {} is already served", self.0)
    }
}

impl std::error::Error for DuplicateTool {}

/// The default instructions sent at initialize.
pub const DEFAULT_INSTRUCTIONS: &str = "Write-safety tools. Send your identity in every call's _meta as io.mws/principal = {agent, session}. plan checks a list of steps and changes nothing; invoke_safe commits a plan under an idempotency_key (a retry with the same key never applies twice; session_query shows what a key did); hold_acquire, hold_release and hold_list take a target for a while. A refusal is a result with isError true and a typed error.code, not a protocol error.";

/// The MCP server over an [`Engine`].
///
/// Tools: `plan`, `invoke_safe`, `session_query`, `hold_acquire`,
/// `hold_release`, `hold_list`, and any [`HostTool`] the host adds.
pub struct MwsServer<D: Domain, J: Journal, H: HoldStore> {
    engine: Mutex<Engine<D, J, H>>,
    clock: Box<dyn Clock>,
    principals: Box<dyn PrincipalSource + Send + Sync>,
    extras: Vec<Box<dyn HostTool<D, J, H>>>,
    info: Implementation,
    instructions: String,
}

impl<D, J, H> std::fmt::Debug for MwsServer<D, J, H>
where
    D: Domain,
    J: Journal,
    H: HoldStore,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MwsServer")
            .field("server", &self.info.name)
            .field("host_tools", &self.extras.len())
            .finish_non_exhaustive()
    }
}

impl<D, J, H> MwsServer<D, J, H>
where
    D: Domain + Send + 'static,
    J: Journal + Send + 'static,
    H: HoldStore + Send + 'static,
{
    /// A server over `engine`, with the OS monotonic clock and
    /// [`SelfAsserted`] principals read from `_meta["io.mws/principal"]`.
    #[must_use]
    pub fn new(engine: Engine<D, J, H>) -> Self {
        Self {
            engine: Mutex::new(engine),
            clock: Box::new(MonotonicClock::new()),
            principals: Box::new(SelfAsserted),
            extras: Vec::new(),
            info: Implementation::new("mws-mcp", env!("CARGO_PKG_VERSION")),
            instructions: DEFAULT_INSTRUCTIONS.to_owned(),
        }
    }

    /// Takes `now_ms` from `clock` instead of the OS clock.
    #[must_use]
    pub fn with_clock(mut self, clock: impl Clock) -> Self {
        self.clock = Box::new(clock);
        self
    }

    /// Takes the principal from `source` instead of the caller's `_meta`.
    /// A host that authenticates its transport maps the connection to an
    /// agent here.
    #[must_use]
    pub fn with_principal_source(
        mut self,
        source: impl PrincipalSource + Send + Sync + 'static,
    ) -> Self {
        self.principals = Box::new(source);
        self
    }

    /// Sets the server name and version sent at initialize.
    #[must_use]
    pub fn with_server_info(mut self, name: &str, version: &str) -> Self {
        self.info = Implementation::new(name, version);
        self
    }

    /// Sets the instructions sent at initialize.
    #[must_use]
    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = instructions.into();
        self
    }

    /// Serves a domain-specific tool beside the built-in ones.
    ///
    /// # Errors
    ///
    /// [`DuplicateTool`] if the name is a built-in's or already added.
    pub fn with_tool(mut self, tool: impl HostTool<D, J, H>) -> Result<Self, DuplicateTool> {
        let name = tool.definition().name.into_owned();
        if TOOL_NAMES.contains(&name.as_str())
            || self.extras.iter().any(|t| t.definition().name == name)
        {
            return Err(DuplicateTool(name));
        }
        self.extras.push(Box::new(tool));
        Ok(self)
    }

    /// Runs `f` on the engine, locked. For a host that serves the engine
    /// beside other front ends (an operator command, a startup check).
    /// Returns `None` if a panic poisoned the lock.
    pub fn with_engine<R>(&self, f: impl FnOnce(&mut Engine<D, J, H>) -> R) -> Option<R> {
        self.lock().map(|mut g| f(&mut g))
    }

    fn lock(&self) -> Option<MutexGuard<'_, Engine<D, J, H>>> {
        self.engine.lock().ok()
    }

    /// Every tool, built-in first.
    #[must_use]
    pub fn tools(&self) -> Vec<Tool> {
        let mut t = wire::definitions();
        t.extend(self.extras.iter().map(|x| x.definition()));
        t
    }

    /// Handles one call. A refusal is a result with `isError`, never a
    /// protocol error; `None` is returned only for a tool this server does
    /// not serve.
    #[must_use]
    pub fn call(
        &self,
        name: &str,
        arguments: JsonObject,
        meta: &JsonObject,
    ) -> Option<CallToolResult> {
        let extra = self.extras.iter().find(|t| t.definition().name == name);
        if extra.is_none() && !TOOL_NAMES.contains(&name) {
            return None;
        }
        let Some(who) = self.principals.principal(None, meta) else {
            return Some(tool_error(
                "principal_required",
                "send _meta[\"io.mws/principal\"] = {\"agent\": \"...\", \"session\": \"...\"}",
            ));
        };
        let now_ms = self.clock.now_ms();
        let Some(mut engine) = self.lock() else {
            return Some(tool_error(
                "journal_unavailable",
                "the engine stopped after an internal failure; restart the server",
            ));
        };
        if let Some(t) = extra {
            let cx = ToolCx {
                engine: &mut engine,
                principal: &who,
                now_ms,
            };
            return Some(t.call(cx, arguments));
        }
        let ctx = Ctx {
            principal: &who,
            now_ms,
        };
        Some(match name {
            "plan" => plan(&mut engine, &ctx, &arguments),
            "invoke_safe" => invoke_safe(&mut engine, &ctx, &arguments),
            "session_query" => session_query(&engine, &who, &arguments),
            "hold_acquire" => hold_acquire(&mut engine, &ctx, &arguments),
            "hold_release" => hold_release(&mut engine, &ctx, &arguments),
            _ => hold_list(&engine, &who, now_ms),
        })
    }
}

fn arg_str<'a>(args: &'a JsonObject, key: &str) -> Result<&'a str, CallToolResult> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| tool_error("invalid_arguments", &format!("{key} must be a string")))
}

fn plan<D: Domain, J: Journal, H: HoldStore>(
    engine: &mut Engine<D, J, H>,
    ctx: &Ctx<'_>,
    args: &JsonObject,
) -> CallToolResult {
    let steps = match wire::parse_steps(args) {
        Ok(s) => s,
        Err((code, msg)) => return tool_error(&code, &msg),
    };
    let guarantee = match args.get("guarantee").map(Value::as_str) {
        None => match engine.journal().mode() {
            Mode::Atomic => Guarantee::AllOrNothing,
            _ => Guarantee::OrderedStop,
        },
        Some(Some("all_or_nothing")) => Guarantee::AllOrNothing,
        Some(Some("ordered_stop")) => Guarantee::OrderedStop,
        Some(Some("compensated")) => Guarantee::Compensated,
        Some(_) => {
            return tool_error(
                "invalid_arguments",
                "guarantee is all_or_nothing, ordered_stop or compensated",
            )
        }
    };
    match engine.plan(ctx, steps, guarantee) {
        Ok(p) => tool_ok(wire::plan_json(&p)),
        Err(r) => wire::refusal_result(&r),
    }
}

fn invoke_safe<D: Domain, J: Journal, H: HoldStore>(
    engine: &mut Engine<D, J, H>,
    ctx: &Ctx<'_>,
    args: &JsonObject,
) -> CallToolResult {
    let (plan_id, key) = match (arg_str(args, "plan_id"), arg_str(args, "idempotency_key")) {
        (Ok(p), Ok(k)) => (p, k),
        (Err(e), _) | (_, Err(e)) => return e,
    };
    let receipt = engine.commit(ctx, plan_id, key);
    let json = receipt.to_json();
    if receipt.is_error() {
        CallToolResult::structured_error(json)
    } else {
        CallToolResult::structured(json)
    }
}

fn session_query<D: Domain, J: Journal, H: HoldStore>(
    engine: &Engine<D, J, H>,
    who: &Principal,
    args: &JsonObject,
) -> CallToolResult {
    let key = match arg_str(args, "idempotency_key") {
        Ok(k) => k,
        Err(e) => return e,
    };
    match engine.session_query(who, key) {
        Some(receipt) => tool_ok(json!({"view": "key", "bound": true, "receipt": receipt})),
        None => tool_ok(json!({"view": "key", "bound": false})),
    }
}

fn hold_acquire<D: Domain, J: Journal, H: HoldStore>(
    engine: &mut Engine<D, J, H>,
    ctx: &Ctx<'_>,
    args: &JsonObject,
) -> CallToolResult {
    let target = match arg_str(args, "target") {
        Ok(t) if !t.is_empty() => t,
        Ok(_) => return tool_error("invalid_arguments", "target must not be empty"),
        Err(e) => return e,
    };
    let Some(ttl) = args.get("ttl_ms").and_then(Value::as_u64) else {
        return tool_error("invalid_arguments", "ttl_ms must be a whole number");
    };
    match engine
        .holds_mut()
        .acquire(ctx.principal, target, ttl, ctx.now_ms)
    {
        Ok(h) => tool_ok(wire::hold_json(&h)),
        Err(r) => wire::hold_refusal(&r),
    }
}

fn hold_release<D: Domain, J: Journal, H: HoldStore>(
    engine: &mut Engine<D, J, H>,
    ctx: &Ctx<'_>,
    args: &JsonObject,
) -> CallToolResult {
    let id = match arg_str(args, "hold_id") {
        Ok(i) => i,
        Err(e) => return e,
    };
    match engine.holds_mut().release(ctx.principal, id, ctx.now_ms) {
        Ok(()) => tool_ok(json!({"released": id})),
        Err(r) => wire::hold_refusal(&r),
    }
}

fn hold_list<D: Domain, J: Journal, H: HoldStore>(
    engine: &Engine<D, J, H>,
    who: &Principal,
    now_ms: u64,
) -> CallToolResult {
    match engine.holds().list(now_ms) {
        Ok(mut holds) => {
            holds.sort_by(|a, b| a.id.cmp(&b.id));
            // Another principal's hold id and fence are never shown: with a
            // self-asserted principal they are all it takes to write
            // through, or release, that hold.
            let rows: Vec<Value> = holds
                .iter()
                .map(|h| {
                    let mut v = wire::hold_json(h);
                    if h.holder.plan_scope() != who.plan_scope() {
                        if let Some(o) = v.as_object_mut() {
                            o.remove("fence");
                            o.remove("hold_id");
                        }
                    }
                    v
                })
                .collect();
            tool_ok(json!({"count": rows.len(), "holds": rows}))
        }
        Err(r) => wire::hold_refusal(&r),
    }
}

impl<D, J, H> ServerHandler for MwsServer<D, J, H>
where
    D: Domain + Send + 'static,
    J: Journal + Send + 'static,
    H: HoldStore + Send + 'static,
{
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(self.info.clone())
            .with_instructions(self.instructions.clone())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(self.tools()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        // The request's own `_meta`, else the context's.
        let meta: JsonObject = request
            .meta
            .as_ref()
            .map(|m| m.0 .0.clone())
            .unwrap_or_else(|| context.meta.0 .0.clone());
        let result = self
            .call(&request.name, request.arguments.unwrap_or_default(), &meta)
            .ok_or_else(|| McpError::invalid_params("unknown tool", None))?;
        Ok(result.into())
    }
}
