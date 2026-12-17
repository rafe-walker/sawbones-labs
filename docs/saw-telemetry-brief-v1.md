# SAW telemetry brief, v1

Goal: every SAW tool leaves a trail, so the cause of a fault can be read from
the logs alone. Trigger: #666. The brain driver was refused at every start, and
the journal only said `sawd: instrument brain: instrument refused the request`
and `saw-driver-spawn: a driver ended: code None, signal Some(9)`. The real
cause (the broker refused `device-tree/model` under the `proc` link with EXDEV)
was never written anywhere, so it took a long debug session to find.

## What SAW logs today (survey, main at 09d9ec5)

- **No log crate anywhere.** Every binary writes free text with `eprintln!`,
  which systemd puts in the journal. There are no levels, no fields, and
  nothing to filter or count on.
- **sawd** (`sawbones-mvp-host`, about 35 lines): startup problems, the state
  directory check, and `log_instrument_error`, which prints the
  `InstrumentError` Display. For `Rejected(WorldText)` that Display is the fixed
  `instrument refused the request`, so **the reason is dropped**. It logs once
  per change of error kind, so later refusals with other reasons are hidden too.
- **driver-host broker and remote** (`broker.rs`, `remote.rs`, `sysfs.rs`):
  **no log at all.** A refused link call (wrong attribute, path outside the
  link, EXDEV/ELOOP, a write not on the table, a bad command) sends its reason
  to the driver only. The three-refusal withhold and the kill that follows are
  silent. Driver `log` frames are dropped (`F::Log => Idle`). Driver stderr goes
  into a bounded in-memory ring that only an error message ever reads. The
  counters in `Stats` (refused writes, crashes, restarts, drops) are never
  printed.
- **saw-driver-spawn**: logs a refusal reason (`refused: ...`) and each exit as
  code and signal, but **not which driver, which pid, or why it was killed**
  (the host asked, a deadline, a cgroup sweep).
- **saw-driver-launch**: one line per failure step. Good, but untagged.
- **saw-driver-\* drivers**: two `eprintln!` each, at start-up failure.
- **Libraries** (supervisor, approvals, interlock, busguard, usb, serial,
  policy, mws-engine, mws-mcp and the rest): print nothing, which is right for
  libraries. Their refusals come back as error values, so the caller must log
  the reason. Today it often does not.

## The event format

One line per event on stderr, **logfmt key=value**, with a fixed first token:

```
saw1 lvl=warn comp=broker ev=link.refused inst=brain drv=saw-driver-brain pid=4182 gen=3 req=17 link=proc verb=read_sysfs path=device-tree/model errno=EXDEV reason="attribute resolves outside the directory" n=1/3
```

Why logfmt and not JSON: a person reads it in `journalctl` without a tool;
`grep ev=link.refused` works; it is cheap to write without a serializer; Kora
and Tentacle read it as a plain line. Why stderr: journald already captures
each unit's stderr with its unit name and pid. When `JOURNAL_STREAM` is set
(systemd sets it), each line starts with the `<N>` syslog priority prefix,
so `journalctl -p warning` filters by level with no extra code.

- **Fixed fields:** `saw1` (format version), `lvl`, `comp`, `ev` (a closed list,
  dotted: `driver.spawn`, `link.refused`, `driver.killed`...).
- **Context fields, when known:** `inst` (instrument id), `drv` (driver name),
  `pid`, `gen` (driver start count), `req` (request or call id), `corr` (an MCP
  call or plan id that started it), `verb`, `link`, `path`, `errno` (symbolic
  name), `decision` (allow, refuse, withhold, kill), `reason`, `ms` (duration),
  `code`, `signal`.
- Values with a space, `=` or `"` are quoted; control and non-printable
  characters become `?`; each value is cut at 160 bytes. Text that came from a
  driver or device is outside text: it goes in its own field (`drv_text`), is
  bounded, and is never parsed for meaning.

## Levels

`error` (something stopped working), `warn` (refused, withheld, killed,
retried), `info` (lifecycle), `debug` (each poll and link call). Default
`info`. Per-component setting through one variable, read once at start:
`SAW_LOG=info,broker=debug,spawner=warn`. sawd also takes `log` in its signed
config later, if Flynn wants that.

## What must be logged

1. **Every refusal, withhold and kill, with its reason and the request that
   caused it.** Broker: link, verb, path or frame name, errno, reason, refusal
   count. Remote: the withhold, with the last refusal reason. Spawner: which
   driver and pid it killed, and why (host asked, deadline, sweep, exit).
   sawd: the full `InstrumentError`, detail included, every time the detail
   changes, not only the kind.
2. **Driver stderr and log frames**, tagged `comp=driver drv=.. inst=.. pid=..
   gen=..`, at most N lines a second per driver (counted when dropped).
3. **Lifecycle:** spawn, launch steps, hello/handshake, describe, probe, open,
   first poll, health changes, close, and exit with code or signal and the
   last stderr line.
4. **Counters and timings:** the existing `Stats` per instrument, plus poll
   time and link-call time (count, max, a few buckets). sawd keeps them in
   memory.

## `sawd diag`

One command, run as the daemon's user, that asks the running daemon for a
plain-text dump: version, uptime, config serial, each instrument (state, last
error with detail, driver pid and generation, counters, last 20 driver lines),
journal and store health. It reads; it changes nothing. The same snapshot is
printed as one `ev=metrics` line every 10 minutes, so it is in the journal
too.

## Privacy

Never log keys, tokens, signatures, config secrets, MCP payload bodies,
reading values in bulk or raw site recordings. Paths and frame names from the
manifest are fine; operator free text and device serial numbers are not
(reduced to a short hash). Tests use synthetic data only.

## Cost on a 2 GB CM4

No new crates: one small std-only workspace crate, `sawbones-telemetry`, that
formats a line and checks the level. A disabled level costs one integer
compare. Counters are atomics. Rate limits on per-poll and driver lines keep
the journal small. Nothing is written to disk by SAW itself; journald does
that and rotates.

## How FlynnOS (Kora, Tentacle) reads it

Plain journald lines starting with `saw1`. Tentacle already ships journal
lines; Kora can match `comp` and `ev`, and alert on `lvl=error`,
`ev=driver.killed` and `ev=instrument.withheld`. No new transport.

## PR plan (one change each, highest value first)

1. **Broker and remote refusal reasons** (#666 class): log each refused link
   call, the withhold and the kill with the reason. driver-host only.
2. **Spawner kill reasons and sawd error detail:** driver name, pid and reason
   on each kill and exit; `log_instrument_error` prints the detail.
3. **`sawbones-telemetry` crate:** the line format, levels, `SAW_LOG`, the
   priority prefix, value quoting and redaction. Std only.
4. **Driver stderr and log frames** into the journal, tagged and rate-limited.
5. **Lifecycle events** in driver-host and the spawner.
6. **Move the free-text `eprintln!` in sawd, the spawner and the launcher** to
   the crate.
7. **Counters and timings,** plus the periodic `ev=metrics` line.
8. **`sawd diag`.**
9. **A CI check** that every `ev=` name is on the closed list, and a doc page
   listing them: [`telemetry-events.md`](telemetry-events.md), checked by
   `ci/check_telemetry_events.py`.

1 and 2 write the `saw1` line format by hand so they can ship first; 6 moves
them to the crate.
