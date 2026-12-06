# Changelog: mws-mcp

The API is **provisional**. Breaking changes are listed here, and announced in an issue, before they merge. Releases are tagged `mws-vX.Y.Z` in this repository.

## Unreleased

## 0.1.0 (tag `mws-v0.1.0`)

- Added `MwsServer<D, J, H>` over `rmcp` 3.12.1 (features `server`, `macros`, `transport-io`; no `chrono`; never vendored): the tools `plan`, `invoke_safe`, `session_query`, `hold_acquire`, `hold_release` and `hold_list`, tool annotations, refusals as `isError` results with `error.code`, an injectable `Clock` (`with_clock`), a `PrincipalSource` (`with_principal_source`, default `SelfAsserted`), and `HostTool` for the host's own tools (`with_tool`). Added the `tiny_tracker` example host and wire tests over an in-process duplex transport. Needs `mws-engine`'s `Engine::with_hook` and `HoldStore::list` changes (see its changelog) (#538).
- `PrincipalSource`, `SelfAsserted` and `PRINCIPAL_META_KEY` now live in `mws_engine::principal` and are re-exported here (#538).
- Added `PrincipalSource` and the self-asserted default reading `_meta["io.mws/principal"]` (#538).
- Created the crate, with no S.A.W. dependencies, checked in CI by `ci/check_mws_standalone.sh` (#538).
