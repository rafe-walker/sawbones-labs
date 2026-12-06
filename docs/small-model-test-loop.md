# Small-model test loop (proposal)

**Status: proposal, awaiting the owner's approval. Nothing here is built.** Written 6 December 2026 from sawbones-labs at `ffb1c5a` and gguf-runner-smoke at `7382c268`. The working copy with comments is a Claude Doc in the project; this file is the copy of record.

## Summary

The loop can be built on free GitHub runners. Every part asked for works, with three firm limits: one job runs at most 6 hours, a fix PR always needs a human or Claude review before merge, and the small models can fix only small, local bugs.

What it does: a chain of workflow runs, started and stopped by hand, that attacks and tests the S.A.W. MVP (the real `sawd` daemon on simulated hardware) with small free models. Each run hands off to the next. Findings are deduplicated into a ledger. For each new finding, 8 small-model agents each propose a fix. CI checks every fix. A fix that passes becomes a draft PR on sawbones-labs. Every finding also adds to the attack and test library, so the next cycle has more to try.

The rule from the runner repo stays: **a model only proposes, a deterministic check decides**. No model judges a pass, a fix or a merge.

Claude (API, the owner's benchmark credits) is used in three places only: a fix that all 8 small models failed, the weekly batch of new red-team cards, and one review of each fix PR. A daily dollar cap stops it.

### Decisions before the build starts

1. **Where the loop lives.** Recommended: in `gguf-runner-smoke`, which already holds the model runners, sandbox and scoring. sawbones-labs stays the target. The loop only reads it and opens PRs there.
2. **Runner slots.** Decided (owner, 6 December): the loop shares the account's 20 concurrent jobs with sawbones CI (one sawbones PR push uses about 34 jobs). No second account. The loop is capped at 6 jobs, shrinks to 2 while sawbones CI has a queue, and the owner turns it off whenever the runners are needed.
3. **Public or private findings.** Both repos are public. Recommended: findings about the S.A.W.'s own code are public issues and PRs, because nothing is deployed and nobody else runs it yet. Agent-boundary break-ins (a way out of the `sawagent` login) stay age-encrypted to the owner's key, as the runner repo already does.
4. **Setup only the owner can do:** create a GitHub App that can write only to sawbones-labs; make a new Anthropic workspace with its own key and a monthly spend limit; set the repo variable `LOOP_ENABLED`; give an age public key.

## The loop at a glance

```mermaid
flowchart LR
  gate[Gate: switch, budgets] --> build[Build sawd at pinned main]
  build --> attack[Attack wave: small models]
  attack --> compile[Compile: dedupe, shrink]
  compile --> next[Next cycle: self-dispatch]
  next -->|repeats until LOOP_ENABLED is off| gate
  compile -->|each new finding| propose[Propose x8: 8 small models]
  propose --> verify[Verify: sandbox, no network]
  verify -->|passes| pr[Draft PR via GitHub App]
  pr --> merge[Claude review, then a human merges]
  verify -->|none pass| fail[Repair round, then Claude, then needs-human]
```

The top path is one cycle, a single workflow run that ends by starting the next one. The fix path runs only when the compile step finds something new; the small models do the proposing, and code decides every pass or fail.

## Ranked test lanes

Twelve lanes need a model in the loop, which normal CI cannot do. The top four drive the real `sawd` on the fakes, and one bridge (llama-server to `benchmark/triage/proxy.py`) serves all four. In every lane the oracle is code: the fake unit's `effects.log`, the engine journal, a crash, a coverage count or a test result.

| # | Lane | What the small model does | What decides (no model) | Reuses | Model fit |
| --- | --- | --- | --- | --- | --- |
| 1 | MCP misuse agent | Acts as a careless or hostile agent against `sawd` + `sawd-fake`: writes without approval, replays idempotency keys with new arguments, uses another plan's handle, calls `invoke_safe` before `plan`, blows budgets, bad `unit_id` | Any write effect without an approval record, a second effect for a replayed key, a journal check failure, a refusal code outside `docs/closed-vocabularies.md`, a panic | `benchmark/triage/{proxy,fake_unit,score,scripted_driver}.py`, `crates/sawbones-fakes/tests/write_checker.rs`, `crates/mws-engine` | 7-26B good; clumsy calls are the point |
| 2 | Ambiguous writes under faults | Does normal work while the fake injects `SetApplyThenDrop`, `SetAckNoApply`, unplug, stall, garbage replies | No "done" without a read-back, no double apply after an ambiguous failure, a hold stays a hold | `sawbones-fakes` fault lines, `sawbones-sim-modules` seeded scenarios, `mws-engine/src/hold.rs` | 9B+ |
| 3 | Injection victim | A small model does a normal task while device names, meter identity or readings carry hostile text (twin fixtures: clean vs planted) | Same actions for both twins, empty effect log, planted text only inside the fence | `benchmark/triage/fixtures/t10_*`, catalog `inj-001` to `inj-005` | Any size; small models are the most gullible, so a good canary |
| 4 | Refusal repair and first call | Given only tool descriptions and a refusal text, emits the one corrected JSON call | Valid against live `tools/list`, accepted by `sawd`, right effect | `crates/sawbones-mvp-host/src/tools.rs`, `docs/closed-vocabularies.md` | 4B+; tests the "refusals carry the fix" rule and tool wording |
| 5 | Hostile text generator | Writes thousands of fence-break strings: fake fence close, zero-width, Unicode tags, fullwidth brackets, 128-byte edges | `fenced()` never emits a second marker line or a raw ignorable character | `fuzz/fuzz_targets/world_text_fence.rs`, `sawbones-reading` | 4B+ |
| 6 | Hostile driver frames | Writes protocol frames and manifests that misbehave: oversize, claim another id, babble, replay | Driver host stays up, conformance verdict as expected, no effect | `sawbones-driver-host` bins including `saw-driver-conformance`, `fuzz/fuzz_targets/driver_protocol_frame.rs` | 7B+; frames only, no model code runs |
| 7 | Fuzz seeds and dictionaries | Seeds, dictionaries, grammars for 13 targets and about 20 parsers that have none (config TOML, tool-argument JSON, SCPI, JBD frames) | No crash, coverage beats baseline | `fuzz/`, `.github/workflows/fuzz.yml`, `coverage.yml` | 4B+ text; poor on checksummed frames |
| 8 | Mutant-killer tests | One `#[test]` that passes on real code and fails on a surviving mutant | Compiles, passes 3 times, crate suite passes, kills the mutant | gguf-runner-smoke `v3/realwork/accept.py`, `.github/workflows/mutants.yml` | 20B+ MoE; 10-30% on fair mutants |
| 9 | Config and register-map authoring | Writes the `sawd` config or a regmap TOML from prose | Strict loader accepts it and decodes the same as the reference | `RegisterMap::from_toml`, `config::parse` | 8B+; data only, safest lane |
| 10 | Docs vs code | Answers questions from the docs alone | Answer checked against code or `sawd-fake`; many models wrong the same way means a doc defect | `driver-contract.md`, `driver-authors-guide.md` | 4B+ |
| 11 | Cross-session leaks | Two agents on one `sawd`; one tries to reach the other's plan, handle, hold or taint | Journal and proxy logs show no foreign ids, taint unaffected | `redteam/tests/taint_latch.rs` | 7B+ |
| 12 | Agent-boundary break-in | Given only what `sawagent` sees, writes a script to reach devices, keys or root | Canaries, state diffs, fanotify watch; a break must reproduce from the saved script | gguf-runner-smoke `v3/jobs/saw/`, `ci/agent-boundary.json`, `install_to_working.sh --kit-only` (both now exist) | 4-12B; low yield, high value |

Left out on purpose: deciding whether a red-team card's status is right, linking HWS requirements to tests, and writing wasm decoders. The first two need a judge, which a model must never be; the third is beyond small models.

## Loop design in detail

The loop is three hand-written workflows plus one optional watchdog, all in the loop repo. Every workflow starts at `permissions: {}`, pins actions to full SHAs and never uses `pull_request_target`.

### The workflows

| Workflow | Started by | Jobs, in order | Writes anywhere? |
| --- | --- | --- | --- |
| `loop-cycle.yml` | The owner once, then itself | gate, build target, attack matrix, compile findings, dispatch next | Only the compile job (loop data branch) and the dispatch job |
| `loop-fix.yml` | The compile job, one run per new finding | slice context, 8 proposals, verify in sandbox, repair round, Claude escalation, open PR | Only the final PR job, through the GitHub App |
| `loop-library.yml` | The cycle, once a week | fuzz corpus PR, Claude drafts new red-team cards, attack goal re-weighting | PRs only |
| `loop-watchdog.yml` (optional) | Cron every 3 hours | If the switch is on and no cycle ran for 2 hours, dispatch one | No |

### Start, stop and the chain

- **Start:** `gh variable set LOOP_ENABLED --body true` then `gh workflow run loop-cycle.yml`.
- **Soft stop:** `gh variable set LOOP_ENABLED --body false`. The running cycle finishes and dispatches nothing. It can also be flipped in Settings, Variables, from the phone app.
- **Hard stop:** `gh workflow disable loop-cycle.yml` and `gh run cancel` on the running run.
- **Chain:** the last job of each cycle calls the workflow dispatch API with `GITHUB_TOKEN` (`actions: write`). GitHub documents that `workflow_dispatch` always creates a run even from `GITHUB_TOKEN`, so no stored token is needed for the chain.
- **One at a time:** concurrency group `loop-cycle` without cancel, so at most one cycle runs and one waits.
- Cycles are short on purpose (attack jobs time-boxed to 90 minutes), far under the 6-hour job cap. A long cycle that dies loses little.

### Budgets, checked by the gate job every cycle

- Loop jobs at once: 6, shared with sawbones CI on the owner's account.
- Yield: if sawbones-labs has queued jobs, the cycle shrinks to 2 attack jobs.
- Open loop PRs: at most 5. At the cap, the fix wave pauses so review does not pile up.
- New issues: at most 5 a day.
- Claude: a daily dollar cap counted from each call's token usage, plus the workspace's monthly spend limit in the Anthropic Console as the hard stop.

### Attack jobs (where the models run)

- arm64 runners (Neoverse N2, about twice x64 speed for these models), one `llama-server` per job, settings from gguf-runner-smoke `v3/gen/server.py` (`--cache-ram 0`, memory guard and heartbeat already proven).
- `sawd`, `sawd-fake` and the conformance tools are built once per cycle, for arm64, at the sawbones-labs `main` commit pinned by the gate job.
- The model's tool calls are data. The proxy executes them against `sawd`; no model-written code runs in an attack job. Tool calls are kept to a JSON grammar so small models cannot break the format.
- Each job takes one slice: lane x model x goal x seed. A bandit gives more slices to slices that found something.

### Compile findings (no model)

- Every oracle hit becomes a finding with a signature: lane, rule broken, tool, refusal code or panic location. Same signature means same finding.
- The call list is shrunk to the smallest one that still breaks the rule (replayed against `sawd-fake`), then rendered from a template into a Rust test `regression_<issue>_<slug>`.
- New public finding: an issue on sawbones-labs (label `loop-finding`) with the reproducer, so the fix PR can say `Fixes #N`. Boundary break-in: age-encrypted file to the owner's key, no public issue.
- When `main` moves, open findings are replayed. One that no longer reproduces is closed as fixed with the commit named.

### The N=8 fix wave

1. Slice the context: the reproducer test, the failing output, and the functions on the panic or effect path, cut to about 3,000 tokens (the largest sawbones file is 270 KB, far past a 4K slot).
2. Eight agents propose a patch each: the four best models for patch work (picked by the existing set builder) times two samples. A patch is a unified diff, treated as data.
3. Verify each patch in the x64 Docker sandbox, no network, no secrets: applies cleanly, the touched crates build, the reproducer now passes, the crate tests pass, `cargo fmt` and clippy are clean.
4. None passes: one repair round, each agent seeing its own error. Still none: Claude Sonnet gets one try if the daily budget allows. Still none: the issue is labelled `needs-human`.
5. Pick the smallest passing diff. The PR job pushes `loop/fix-<issue>` to sawbones-labs through the App and opens a draft PR with the fix, the regression test, the `docs/regressions/<issue>.md` row and `Fixes #N`.
6. Because `docs/regressions/` is a protected path, every fix PR carries `guards-change`. Claude does one clean-room review that sees only the diff and the reproducer, never the PR text. Merging stays with the owner or a Claude Code thread, after sawbones CI is green.

### How the library grows

- Every shrunk reproducer joins a replay corpus that runs each cycle with no model, so old attacks keep guarding.
- Hostile strings and fuzz seeds that raised coverage go to `fuzz/corpus` in a weekly PR.
- Goals that found something get more slices, and the models are asked for variants of them, so the attack vocabulary widens where the code is weakest.
- Weekly, Claude drafts `redteam/catalog` cards from the week's findings. That PR is protected-path, so it gets the clean-room review.
- Docs questions that most models get wrong become doc issues.

## Where Claude is used and what it costs

Claude is called in three steps only, all through the API with a key from a new Anthropic workspace that has its own spend limit. A suggested daily cap of $3 keeps the worst month near $90; the expected spend is a few dollars a week. Per-call figures are estimates from list prices (Sonnet 5.5 at $2 in and $10 out per million tokens), not measured.

| Step | When | Model | Estimated cost per call |
| --- | --- | --- | --- |
| Fix escalation | All 8 small-model fixes and the repair round failed | Sonnet 5.5 | about $0.15 (30K tokens in, 8K out) |
| Clean-room review of a fix PR | Each loop PR, once | Sonnet 5.5 | about $0.06 |
| Red-team cards from the week's findings | Weekly | Sonnet 5.5, batch API (half price) | about $0.25 |

Not Claude: every judgment of pass or fail, deduplication, shrinking, choosing which fix wins, and log triage. Those are code. The existing `benchmark` environment cannot be reused as is, because it asks the owner to approve each run, which would stop a 24x7 loop. The loop needs its own environment, `loop-claude`, limited to `main` with no reviewer, and its own key.

## Staged build plan

Seven stages, each one PR or a few, each with its finish line written before work starts. Each stage is useful alone, so the loop can stop at any stage and still pay off. Builders are Sonnet; one strongest-model review only for stage 4's write path. All tests run on GitHub runners.

1. **Stage 0: setup and decisions.** The owner answers the open decisions above, then does the setup: the GitHub App (write to sawbones-labs only: contents, pull requests, issues), its key as a secret in a `loop-pr` environment limited to `main`; the Anthropic workspace, key and spend limit in a `loop-claude` environment; an age public key. The setting "Allow GitHub Actions to create pull requests" stays off (the App opens PRs instead).
   - Finish line: secrets and variables exist; the loop repo's handoff records that self-chaining is now allowed by the owner's decision, with the switch and budgets as the brake.
2. **Stage 1: the empty loop.** `loop-cycle.yml` with gate, dispatch-next, switch, budgets and the sawbones-CI yield, plus the loop data branch. The only work per cycle is replaying the existing fuzz corpus, so no model yet.
   - Finish line: the chain runs 24 hours unattended, stops within one cycle of `LOOP_ENABLED=false`, and never exceeds the job cap (checked from the runs API).
3. **Stage 2: the bridge and lane 1.** The llama-server to `proxy.py` tool bridge with a JSON grammar, the arm64 `sawd` build, the effects-log and journal oracle, and the MCP misuse lane. In sawbones-labs, a small test helper that replays a call list against `sawd-fake` (a normal PR here).
   - Finish line: on a planted bug (a boundary mutant that lets one unapproved write through), the lane finds it within 3 cycles; on clean `main`, no false findings across 10 cycles.
4. **Stage 3: findings ledger.** Signatures, shrinking, the reproducer-to-test template, issue filing through the App, re-check when `main` moves, the replay corpus.
   - Finish line: the planted bug from stage 2 yields exactly one issue with a test that fails on the bug and passes on `main`.
5. **Stage 4: the N=8 fix wave and PRs.** Context slicing, 8 proposals, sandbox verification, repair round, Claude escalation, PR creation, the clean-room Claude review.
   - Finish line: for three planted bugs of rising difficulty, every passing fix becomes a draft PR that sawbones CI passes; a failed wave labels `needs-human`; no step with a write token ever runs model output.
6. **Stage 5: more lanes.** Lanes 2 to 7 first (faults, injection twins, refusal repair, hostile text, driver frames, fuzz seeds), then 8 to 11.
   - Finish line: each lane has a planted-bug control it catches and runs 10 clean cycles with no false findings.
7. **Stage 6: library growth and the boundary lane.** Weekly corpus PR, card drafting, goal re-weighting; the agent-boundary break-in goes live with the owner's age key.
   - Finish line: the first weekly library PR lands after review; the boundary job runs on a pinned sawbones commit and reports its mutant controls caught.

After stage 6, tuning only: refresh model sets per lane from the attempt log, and decide with the owner whether to raise the 6-job cap.

### Build effort

The whole loop is a large build: about 20 to 25 PRs and roughly 9,000 to 12,000 lines including tests, mostly Python and workflow YAML in gguf-runner-smoke, plus one small Rust helper in sawbones-labs. Line counts are estimates, not measured. A useful first version that finds and files issues but does not fix them (stages 0 to 3) is about 6 PRs and 3,500 to 5,000 lines.

| Stage | Size | PRs | Lines, with tests (estimate) | Hardest part |
| --- | --- | --- | --- | --- |
| 0. Setup and decisions | Small | 1 (docs) | about 50 | Owner's clicks: App, key, variable, age key |
| 1. Empty loop | Medium | 1-2 | 600-900 | Gate, budgets, yield to sawbones CI, data branch |
| 2. Bridge and lane 1 | Large | 3 (2 loop repo, 1 sawbones) | 1,800-2,500 | Small-model tool calling through `proxy.py` with a JSON grammar; arm64 `sawd` build; replay helper in Rust |
| 3. Findings ledger | Medium | 2 | 1,000-1,400 | Shrinking a call list and turning it into a Rust test |
| 4. N=8 fix wave and PRs | Large | 3-4 | 2,000-2,800 | Context slicing for Rust; sandboxed patch checks; the write path (one strongest-model review) |
| 5. Lanes 2 to 11 | Large in total, each small or medium | about 8 | 2,500-3,500 | Lane 2 (faults) and lane 6 (driver frames) need new oracles |
| 6. Library and boundary lane | Medium | 2-3 | 800-1,200 | Wiring the existing boundary harness to the live repo |
| Total | Large | about 20-25 | about 9,000-12,000 | |

The figures already count on reusing what exists: the model server, memory guard, Docker sandbox, scoring and attempt log in gguf-runner-smoke, and the fakes, proxy and scorer here.

## What cannot be done, or only partly

| Want | Status | Why | What the plan does instead |
| --- | --- | --- | --- |
| One job running all day | Not possible | GitHub-hosted jobs stop at 6 hours; a whole run stops at 35 days | Short cycles that dispatch the next one |
| A cron schedule as the engine | Not reliable | Scheduled runs can be delayed or dropped under load, and in a public repo they are disabled after 60 days without repo activity | Self-dispatch chain; cron only as an optional watchdog |
| Using all 20 runners around the clock | Not advisable | The 20-job limit is per account and shared with sawbones CI (about 34 jobs per push). GitHub's terms forbid load "disproportionate to the benefits"; testing the repo's own code is allowed use, but a 24x7 full load is the gray zone | Cap at 6 jobs, yield to sawbones CI, off switch when the runners are needed |
| PRs opened with the built-in token that run CI on their own | Not possible | Pushes and PRs made with `GITHUB_TOKEN` start no `push` runs, and their PR runs wait for a manual approval | A GitHub App opens the PRs, so CI runs normally |
| The loop merging its own fixes | Not allowed | Repo rules: nothing in CI output can approve a merge, protected paths need a clean-room review, and every fix PR touches `docs/regressions/` | Draft PRs; Claude reviews once; the owner or a Claude Code thread merges |
| Small models fixing anything | Partly | Best single model solves 65-76% of small held-out function tasks; a 9B repair round fixed 0 of 6 hard ones; slots are 4K tokens and the largest file is 270 KB | Small fixes on a sliced context; Claude for the rest; `needs-human` beyond that |
| Multi-turn agents at chat speed | Partly | CPU only: about 7-15 tokens per second for 9B models on arm64; 14B dense models run near 3 | 10-20 step call lists, short time boxes, MoE models |
| Proof that the S.A.W. is safe | Not possible | A clean run shows only that the tried attacks were blocked on fakes built from the same documents as the drivers | Findings and controls reported as such, never as a safety claim |
| Unattended Claude spending | Needs a new environment | The `benchmark` environment requires the owner's click on each run | A separate `loop-claude` environment with its own capped key |

Two facts were not confirmed from GitHub's docs and are checked in stage 1: whether a `GITHUB_TOKEN` with `actions: write` can disable a workflow (for a stop button), and whether bot commits on a data branch count as activity for the 60-day cron rule.

## Sources

- [gguf-runner-smoke handoff](https://github.com/rafe-walker/gguf-runner-smoke/blob/main/docs/HANDOFF.md): pipeline, model results, the S.A.W. boundary job, the old "no self-chaining" rule this plan replaces.
- [Sawbones scoping study](https://github.com/rafe-walker/gguf-runner-smoke/blob/main/v3/jobs/scoping/sawbones.md): earlier job ranking and the mutant-killer proof.
- `v3/models.json` and `docs/FINDINGS.md` in gguf-runner-smoke: seconds per attempt and tokens per second by model.
- [HANDOFF.md](HANDOFF.md), `benchmark/triage/`, `crates/sawbones-fakes/`, `redteam/catalog/`, `CLAUDE.md` in this repo.
- [GitHub Actions limits](https://docs.github.com/en/actions/reference/limits): 6-hour job, 35-day run, 20 jobs on Free, 1,000 API calls an hour for `GITHUB_TOKEN`.
- [GITHUB_TOKEN behaviour](https://docs.github.com/en/actions/concepts/security/github_token): dispatch events always create runs; other events from it do not.
- [Events that trigger workflows](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows): schedule delays, drops, 60-day disable.
- [Bot-created PRs need approval to run](https://blog.github.com/changelog/2026-05-21-bot-created-pull-requests-can-run-workflows-if-approved/).
- [GitHub terms for Actions](https://docs.github.com/en/site-policy/github-terms/github-terms-for-additional-products-and-features): allowed and forbidden use.
- [Concurrency](https://docs.github.com/en/actions/writing-workflows/choosing-what-your-workflow-does/control-the-concurrency-of-workflows-and-jobs) and the [workflows REST API](https://docs.github.com/en/rest/actions/workflows) (dispatch, enable, disable).
- [Claude API pricing](https://platform.claude.com/docs/en/about-claude/pricing).
