//! # mws-mcp (PROVISIONAL)
//!
//! The MCP server surface for [`mws_engine`] (#538): the generic
//! write-safety tools served over the official Rust MCP SDK (`rmcp`, default
//! features off, so no `chrono`), generic over the engine's domain plug-in.
//!
//! [`MwsServer`] wraps an [`mws_engine::engine::Engine`] behind a lock and
//! serves:
//!
//! | tool | arguments | answer |
//! |---|---|---|
//! | `plan` | `ops` (each `op`, `target`, `args`, `if_version`, `as`, `fences`), optional `guarantee` | the plan (`plan_id`, `steps`, `next_call`, ...), or `isError` with every problem |
//! | `invoke_safe` | `plan_id`, `idempotency_key` | the write-result/0.1 receipt |
//! | `session_query` | `idempotency_key` | `bound` and the stored receipt |
//! | `hold_acquire` | `target`, `ttl_ms` | the hold and its fence |
//! | `hold_release` | `hold_id` | `released` |
//! | `hold_list` | none | every live hold |
//!
//! The first three names and their argument names follow S.A.W.'s MCP
//! server, so that S.A.W. can switch over later. S.A.W. has no hold tools of
//! its own (it holds through `hold.acquire` and `hold.release` steps in
//! `plan`); the three `hold_*` tools are new here.
//!
//! A refusal is a tool result with `isError: true` and
//! `structuredContent.error.code`, never a protocol error. The principal of
//! each call comes from a [`PrincipalSource`] (default [`SelfAsserted`],
//! read from `_meta["io.mws/principal"]`), and the time from an injectable
//! [`Clock`].
//!
//! A host adds its own tools with [`HostTool`] and [`MwsServer::with_tool`];
//! they run under the same lock, principal and clock.
//!
//! ```no_run
//! # use mws_mcp::*;
//! # async fn run<D, J, H>(engine: mws_engine::engine::Engine<D, J, H>) -> Result<(), Box<dyn std::error::Error>>
//! # where D: mws_engine::domain::Domain + Send + 'static, J: mws_engine::journal::Journal + Send + 'static, H: mws_engine::hold::HoldStore + Send + 'static {
//! use rmcp::ServiceExt;
//! let service = MwsServer::new(engine).serve(rmcp::transport::stdio()).await?;
//! service.waiting().await?;
//! # Ok(()) }
//! ```
//!
//! The SDK is never vendored: its build script sets git's hooks path two
//! folders above its manifest when `.git` and `.githooks` exist there. The
//! API is provisional; see `CHANGELOG.md`.

mod clock;
mod server;
mod wire;

pub use clock::{Clock, MonotonicClock};
pub use mws_engine::principal::{PrincipalSource, SelfAsserted, PRINCIPAL_META_KEY};
pub use server::{DuplicateTool, HostTool, MwsServer, ToolCx, DEFAULT_INSTRUCTIONS};
pub use wire::{tool_error, tool_ok, TOOL_NAMES};

/// The version of the engine this surface was built against.
pub const ENGINE_VERSION: &str = mws_engine::VERSION;

#[cfg(test)]
mod tests {
    use super::*;
    use mws_engine::principal::Assurance;
    use serde_json::{Map, Value};

    #[test]
    fn self_asserted_needs_both_fields() {
        let meta: Map<String, Value> = serde_json::from_value(serde_json::json!({
            "io.mws/principal": {"agent": "claude-main", "session": "s1"}
        }))
        .unwrap();
        let p = SelfAsserted.principal(None, &meta).unwrap();
        assert_eq!(p.agent, "claude-main");
        assert_eq!(p.assurance, Assurance::SelfAsserted);
        let partial: Map<String, Value> = serde_json::from_value(serde_json::json!({
            "io.mws/principal": {"agent": "claude-main"}
        }))
        .unwrap();
        assert!(SelfAsserted.principal(None, &partial).is_none());
    }

    #[test]
    fn engine_version_is_visible() {
        assert_eq!(super::ENGINE_VERSION, mws_engine::VERSION);
    }
}
