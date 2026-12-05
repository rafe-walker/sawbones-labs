# Changelog: mws-engine

The API is **provisional**. Breaking changes are listed here, and announced in an issue, before they merge. Releases are tagged `mws-vX.Y.Z` in this repository.

## Unreleased

- **Breaking (provisional API), from FlynnOS's feedback on the traits:** `Problem` gains `message`; `Prepared` gains `after`, recorded in the staged view; `Staged` gains `targets()`; `validate_batch` returns `BatchCheck { problems, warnings }`; `inverse` takes the version the step left behind; `is_handle` is now `$`, a letter, then letters, digits or `_`; `PrincipalSource` and `SelfAsserted` move here from mws-mcp (re-exported there). Additive: `JournalError::{Unknown, Invalid, IdTaken}` (an `IdTaken` batch is prepared again once), `HoldRefusal::{NoSuchTarget, Unavailable}`, a default `Domain::apply` that refuses, `conformance::holds` for any `HoldStore`; `records` sequences need not be contiguous; a stored hold's assurance is never trusted (#538).
- Minted version tokens hash the tags `mws/version-content/1` and `mws/version/1` (S.A.W.'s were `saw/...`), so S.A.W.'s tokens change value when it switches to the engine; tokens only live within a boot epoch, so nothing stored breaks. The receipt always writes `mws.guarantee` and `mws.values` (empty when nothing moved). Receipt enums are `non_exhaustive` (#538).
- Added the minted `v:`/`pv:` version helper (`VersionLedger`, `MemoryLedger`, `mint`) and the MCP-free `receipt` module (the write-result/0.1 receipt with `before` values, batch handles and a host extension key) (#538).
- Added the provisional traits and types: `Domain` (staged view, batch check, ordered `apply` and atomic `prepare`, `only_tightens`, `inverse`), `HostHook`, `Journal` (`Mode::Ordered` and `Mode::Atomic` with `commit_atomic` checking versions and fences inside the append), `HoldStore` with `Fence` and the in-memory `MemoryHolds`, `Principal` (idempotency keys scoped to the agent; plans and holds to agent and session), `Step` (batch-local `$handles`, reserved `for_each`), opaque `Version`, and `EngineConfig` (#538).
- Created the crate, with no S.A.W. dependencies, checked in CI by `ci/check_mws_standalone.sh` (#538).
