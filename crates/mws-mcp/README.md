# mws-mcp (provisional)

The MCP server surface for [`mws-engine`](../mws-engine): the generic write-safety tools, served with the official Rust MCP SDK (`rmcp`, default features off, so no `chrono`), generic over the engine's domain plug-in. No hardware and no S.A.W. dependencies (#538); `ci/check_mws_standalone.sh` checks that the crate builds on its own.

```rust
let (engine, _) = my_host::engine();           // Engine<D, J, H>
let server = MwsServer::new(engine)            // OS clock, self-asserted principals
    .with_clock(my_clock)                      // optional: any Fn() -> u64 (ms)
    .with_principal_source(my_source)          // optional: any PrincipalSource
    .with_tool(MyReadTool)?;                   // optional: host tools beside the built-in ones
server.serve(rmcp::transport::stdio()).await?.waiting().await?;
```

## Tools

| tool | arguments | answer |
|---|---|---|
| `plan` | `ops`: 1 or more of `{op, target?, args?, if_version?, as?, fences?}`; `guarantee?` (`all_or_nothing`, `ordered_stop`; default by journal mode) | `plan_id`, `guarantee`, `expires_ms`, `suggested_key`, `steps` (reads, warnings), `warnings`, `next_call`; or `isError` with `error.problems` and no plan id |
| `invoke_safe` | `plan_id`, `idempotency_key` | the write-result/0.1 receipt (`mws`, and `engine` with the typed refusal) |
| `session_query` | `idempotency_key` | `{bound, receipt?}` |
| `hold_acquire` | `target`, `ttl_ms` | `{hold_id, target, fence, expires_ms, holder}` |
| `hold_release` | `hold_id` | `{released}` |
| `hold_list` | none | `{count, holds}` |

`plan`, `invoke_safe`, `session_query`, their argument names and the error shape follow S.A.W.'s MCP server (`ops` and `op` are S.A.W.'s spellings; `steps` and `kind` are accepted too). S.A.W. has no hold tools (it holds through `hold.acquire` and `hold.release` steps in `plan`), so `hold_*` are new.

**Errors.** A refusal is a tool result with `isError: true` and `structuredContent.error.code` (`invalid_arguments`, `principal_required`, `locked`, `no_such_hold`, `too_many_holds`, ...); for `invoke_safe` the receipt is the structured content and `isError` is true only for a refusal before any effect (the key is then free). An unknown tool is a protocol error.

**Identity.** Each call's `_meta["io.mws/principal"]` is `{"agent": "...", "session": "..."}` unless the host supplies a `PrincipalSource`. Idempotency keys belong to the agent, plans and holds to agent and session.

**Annotations.** `plan`, `session_query` and `hold_list` are read-only; `invoke_safe` is not read-only, destructive and idempotent (a key is always required, and a replay never applies twice); `hold_acquire` is additive; `hold_release` is destructive and idempotent.

**Host tools.** Implement `HostTool` (definition and `call`, with the engine, principal and time in `ToolCx`) and add it with `MwsServer::with_tool`. Writes should still go through `plan` and `invoke_safe`.

**Atomic journals.** An atomic journal checks fences itself, under the append, against its own hold state, so the host's `HoldStore` must be a view of the same store (see the tiny tracker).

## The tiny tracker

`examples/tiny_tracker` is a toy tracker (`item.create`, `item.update`, `item.link`, `item.cancel`) over an in-memory atomic journal and in-memory holds, served on stdio, with one host tool (`item_get`):

```sh
cargo run -p mws-mcp --example tiny_tracker
```

The tests in `tests/` drive it over an in-process duplex transport.
