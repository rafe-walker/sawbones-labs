# SAW telemetry events

The closed list of `ev=` names that the S.A.W. tools emit as `saw1` lines
(see the [telemetry brief](saw-telemetry-brief-v1.md) for the line format). A
new event needs a row here in the same pull request: `ci/check_telemetry_events.py`
reads this table, finds every event name in the non-test source of `crates/*/src`
and fails when a name is missing here, when a row here is no longer in the code,
or when the component or a literal level in the code differs from the row.

One row per name: the name in backticks, the component (`comp=`), the level or
levels (`lvl=`) and what it means. Test-only names are not listed.

| Event | Component | Levels | Meaning |
| --- | --- | --- | --- |
| `boot.counter` | sawd | warn | The boot counter in the state directory cannot be read or written; version tokens use a random epoch. |
| `config.invalid` | sawd | error | The configuration file is invalid; the daemon exits. |
| `daemon.listening` | sawd | info | The daemon is up and listening. |
| `dev.own_uid` | sawd | warn | `--allow-own-uid` development mode is on: the daemon's own user may be a principal. |
| `driver.close` | driver_host | info | The host asked the driver to close the instrument. |
| `driver.describe` | driver_host | info | The driver's manifest matched the admitted one. |
| `driver.exit` | driver_host, spawner | info, warn | The driver process ended; warn when it was not a clean close or a signal ended it. |
| `driver.hello` | driver_host | info | The driver answered `hello` as the admitted driver. |
| `driver.killed` | driver_host | warn | The host killed a driver process; the reason is in the line. |
| `driver.log` | driver | info | One log frame from a driver (outside text, in `drv_text`). |
| `driver.log.suppressed` | driver | info | Driver text lines were not written because of the rate limit. |
| `driver.open` | driver_host | info | The instrument was opened and is the one asked for. |
| `driver.probe` | driver_host | info, warn | The driver answered the probe (start-up writes it for present; a failed probe is `driver.start.failed`, step `probe`). |
| `driver.ready` | driver_host | info | The first successful poll after an open. |
| `driver.spawn` | spawner | info | The spawner started a driver process. |
| `driver.start` | driver_host | info | The driver process was spawned. |
| `driver.start.failed` | driver_host | warn | A start-up step (spawn, hello, describe, stage2, probe or open) failed. |
| `driver.stderr` | driver | info | One stderr line of a driver (outside text, in `drv_text`). |
| `driver_record.unavailable` | sawd | warn | The driver record could not be opened; driver events are not recorded. |
| `engine.journal` | sawd | info | The engine journal's state at start-up (orientation line). |
| `engine.journal.build_failed` | sawd | error | The engine could not be built over its journal; start-up is refused. |
| `engine.journal.open_failed` | sawd | error | The engine journal could not be opened; start-up is refused. |
| `engine.journal.settle_failed` | sawd | error | The engine journal could not settle a restart; start-up is refused. |
| `fatal` | sawd | error | The daemon cannot continue and exits. |
| `handles.failed` | sawd | warn | The read-handle index failed while running; reads return no `rd-N` handle from now on. |
| `handles.unavailable` | sawd | warn | The read-handle index could not be opened; reads return no `rd-N` handle. |
| `instrument.error` | sawd | warn | An instrument reported an error (kind, reason and driver detail in `drv_text`). |
| `instrument.health` | driver_host | info, warn | An instrument's health changed; warn when it is now faulted or absent. |
| `instrument.log.suppressed` | host | info | Lines dropped by an instrument's log budget (`n=` is the count), reported when its window ends. |
| `instrument.withheld` | broker | error | The instrument is withheld after repeated link refusals. |
| `link.failed` | broker | info | The host tried a link call and the link said no. |
| `link.failed.suppressed` | broker | info | Further distinct link failures of this process are no longer logged. |
| `link.refused` | broker | warn | The broker refused a link call (errno, reason and refusal count in the line). |
| `metrics` | sawd | info | The periodic per-instrument counters and poll timings. |
| `metrics.sawd` | sawd | info | The daemon's own uptime and instrument count. |
| `outbox.unavailable` | sawd | warn | The outbox could not be opened; serving without it. |
| `ready` | spawner | info | The spawner is ready; its inherited uid and capability sets are fields. |
| `spawn.refused` | spawner | warn | The spawner refused a spawn request (`decision=refuse`). |
| `stale.cleaned` | spawner | info | Driver groups left by a crashed spawner were killed and removed. |
| `start.failed` | spawner | error | The spawner could not start; it exits. |
| `state_dir.reachable` | sawd | error | The state directory is reachable by group or others; the daemon stops. |
| `store.sync_local` | sawd | warn | The background sync of the reading store could not start; it syncs on the unit thread. |
| `store.unavailable` | sawd | warn | The reading store could not be opened; serving without it. |
| `unit.panicked` | sawd | error | The unit thread panicked; the daemon stops. |
