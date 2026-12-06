# Instrument drivers: the contract

Status: **draft for the owner's review, 5 December 2026**, with the fixes from its security review (section 10) folded in. Decided by the owner on 5 December: every instrument is a separate program, hot-swappable into a running S.A.W., and the core carries no instrument code (see the row "Instruments are separate driver programs" in [DECISIONS.md](DECISIONS.md)). This document says how. The migration plan is at the end.

For writing a driver as an outside developer, see the [driver author's guide](driver-authors-guide.md).

## Why

The [project document](project-document.md) has two kinds of instrument: **modules** (a small board with its own sensor and manifest, on USB-C, speaking the module protocol) and **bought devices**, each reached through "one out-of-process driver per family: probe, open, describe, read, invoke, subscribe, health, close" (module standard, layer 4). Its Rust section adds: outside tools run as sandboxed child processes behind one typed driver protocol, and GPL code never links into the Apache-2.0 daemon.

What was built for the MVP is a third kind: readers compiled into `sawd`. Every instrument anyone adds means a new build of the core, every user carries every reader, and a crash in a reader is a crash in the core. That is the drift this contract removes.

## The shape in one paragraph

A **driver** is an executable, written in any language, that serves one family of instruments. `sawd` starts one driver process per configured instrument, as a separate unprivileged user, and talks to it over its standard input and output with length-prefixed JSON frames. The driver never touches a device: `sawd` reads and writes the device and passes the bytes along, and every write is checked against a safety table the owner reviewed. The driver describes itself in a **manifest** (channels, settings, the frames it asks to write). Everything a driver says is untrusted data. `sawd` keeps every rule: trust tiers, cross-checks, the policy engine, the latch, the interlock and bus guard, the journal. Drivers are admitted by hash in the configuration the owner signs, and attach and detach on a running `sawd` without a restart.

## 1. Process model

| Choice | Decision | Why |
| --- | --- | --- |
| Runtime | A native executable per driver, in its own process. | Design layer 4 and Rust rule 2. Any language works, which matters for an open-source project, and today's Rust readers become drivers by wrapping them, which gets the meter ready before the hardware arrives. |
| Granularity | One driver program per family (one for OWON SCPI meters, one for hwmon and IIO sensors, ...). One process per configured instrument, so one bad instrument never takes down another. | Design layer 4. A crash costs one instrument. |
| WebAssembly | Not now; a second runtime later. Because every device access is brokered by `sawd` (section 3), a driver needs no imports beyond its pipe, so a WebAssembly component can carry the same messages through the plugin host's runner, with a stronger sandbox by construction. | THREAT-MODEL lists drivers in the plugin ring; the v0 plugin host runs only `decode` and keeps no state between frames yet (#173). |
| Simulation | Every driver ships a sim mode that replays a recorded session (design layer 4, "a sim driver replays recorded sessions"). CI runs drivers in sim mode only. | Hardware-free CI on free runners. |

## 2. Wire protocol

**Transport.** The driver's stdin and stdout. Each frame is a 4-byte big-endian length, then that many bytes of UTF-8 JSON. Maximum frame 64 KiB; a longer length is a protocol fault and the driver is killed. stderr goes to a bounded log ring that `sawd` keeps as outside text. Unknown fields are refused, not ignored.

**Requests and replies.** `sawd` sends requests, each with an `id` (u64) and a deadline in milliseconds. The driver answers each with exactly one reply carrying the same `id`. A driver may also send **events** (section 2.3) and **link calls** (section 3) at any time.

### 2.1 The verbs

These are the design's eight, mapped to the reader contract that exists today (`sawbones-instrument`), so the core's host loop changes as little as possible.

| Verb | Request | Reply | Today's trait method |
| --- | --- | --- | --- |
| `hello` | protocol versions `sawd` speaks | chosen version, driver name, driver version, families | none (new) |
| `probe` | the instrument's configured links | `present`, `absent` or `unsupported`, with a reason | none (new): cheap check, no side effects on the device |
| `open` | instrument id, link handles, operator settings | the identity the device gave (model, serial, firmware as outside text) | `identify` |
| `describe` | none | the manifest (section 4), which must match the one admitted | none: today this is code in `sawd` |
| `read` | none | zero or more observations | `poll` |
| `invoke` | one change to the instrument's own settings | outcome: applied, read back, confirmed or not | `Configurable::configure` |
| `subscribe` | channels, maximum rate | ack; observations then arrive as events | none (new): for streams such as the radar and the taps |
| `health` | none | the driver's counters (timeouts, refusals, malformed replies) | `health` |
| `close` | none | ack; the driver exits within its deadline | `Drop` |

`invoke` is only for the instrument's own settings (a meter's function or range). A driver has no verb that acts on the thing under test. When the S.A.W. grows driver-carried actions (serial sends, switched rails), they go through `sawd`'s policy engine and the existing `invoke_safe` and `invoke_signed` lanes, and reach the wire only as link writes that `sawd` checks (section 3).

### 2.2 Observations

An observation from a driver is what `sawbones_reading::Observation` is today: a channel name, a quantity and unit from the shared vocabulary (`sawbones_instrument::vocab`), a value as an integer mantissa and exponent, a timestamp with how it was obtained, and the raw bytes it came from. `sawd` checks each one against the admitted manifest: the channel must be declared, the quantity and unit must be the declared ones, the value within the declared range, text bounded and kept as outside text. A driver **cannot** name a trust tier; only `sawd` makes a `Reading`. An observation that fails a check is dropped and counted, and the instrument's health shows it.

### 2.3 Events

Unsolicited frames from the driver: `observations` (after `subscribe`), `log` (bounded outside text), `link_call` (section 3; a write is bound to a running `invoke`, see 3.2) and `bye` (the driver is exiting). Unsolicited frames from `sawd`: `link_data`, the bytes `sawd` read from a link, and `link_result`, the answer to a `link_call`. A write `link_call` names a manifest frame and its slot values, never raw bytes; the Rust SDK maps a reader's bytes back to the frame. `sawd` writes to each driver without blocking, with a bounded outgoing queue, so a driver that stops reading cannot stall it. `sawd` applies a token-bucket rate limit per driver and a bounded queue; excess is dropped and counted, never buffered without bound.

### 2.4 Faults and timeouts

Every request has a deadline. A missed deadline, a malformed frame, a reply to an unknown `id`, a frame over the size limit or an exit counts against the instrument's health, with the same meaning a failed poll has today (`InstrumentError`). After the existing `FAULTED_AFTER_FAILURES` the instrument is withheld, the process is killed, and `sawd` restarts it with the reopen back-off that exists today (`REOPEN_FLOOR_MS` doubling to `REOPEN_CAP_MS`). Counters carry over to the new process, as they carry over to a new reader today. A restarted driver must give the identity `sawd` pinned at first open, or the instrument stays withheld (`IdentityChanged`).

### 2.5 Versions

`hello` carries protocol `major.minor`. `sawd` refuses a different major. A minor adds only optional fields and verbs, and a driver that does not know a verb answers `unsupported`. The manifest has its own `schema` version with the same rule.

## 3. Links: no device reaches a driver

Today's rule (bench MVP conventions, rule 5) is that a reader never opens a device itself; the host hands it a link. Across the process boundary the rule gets stronger: **no device descriptor ever reaches a driver**, not even a read-only one. On Linux a read-only tty descriptor still accepts most ioctls: it can change the baud rate (for `sawd` too), toggle DTR and RTS (which resets an ESP32 or Arduino on a tapped line), send a break (a SysRq on a tapped Linux console) or change the line discipline. So `sawd` alone holds each device, and the driver gets bytes.

### 3.1 Link kinds

| Link | What the driver gets | Checked by `sawd` |
| --- | --- | --- |
| `serial_listen` (a tap, the radar) | `link_data` frames with the bytes `sawd` read. No way to send. | `sawd` opened the port read-only and never writes it. |
| `serial` (the meter) | `link_data` frames, and a `link_call` to write a frame. | Every write passes the safety table and the write list (3.2). |
| `sysfs` | A `link_call` naming an attribute under the configured device directory. Read only. | Name on the manifest's list; opened with `openat2(RESOLVE_BENEATH)` from the directory's real path; bounded read (`sawbones_instrument::sysfs`). |
| `command` (ethtool; `busctl` for the Pinecil) | A `link_call` naming a command line from the manifest, with typed arguments. | Fixed command lines and object paths only, run by `sawd` with today's `RunLimits`. A command that changes something (a D-Bus `WriteValue` or `Set`, which on the Pinecil sets the tip temperature) has an effect class and is treated as a write (3.2). |
| `none` | | A driver that only computes. |

**The `sysfs` link as built (step 4).** A `read_sysfs` call names one attribute; `sawd` refuses it (and counts a refusal) unless the name is on the admitted manifest's `sysfs` list and is a plain file name (no separator, not `.` or `..`; a manifest that lists anything else is not admitted). The directory is the configured one, resolved to its real path on each read, and the file is opened with `openat2(RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)` through `rustix`'s safe wrapper, so the kernel refuses any link or `..` that leaves it; a link that stays inside is followed. On a kernel without `openat2` (before 5.6) `sawd` canonicalises the name and refuses anything whose real path is not under the directory; that check has a gap between check and open that `openat2` does not, which nothing but the kernel can use under `/sys`. Only a regular file is read, at most `ATTR_MAX_BYTES` (4096): a longer file is a failed read, never a value cut short. A missing attribute and a read that fails answer `failed` (the first with the word `absent`), are not refusals, and do not count toward withholding. Link calls have their own, larger token bucket than events, because a driver such as the POWER-Z reader makes tens of them per poll and each is waited on. The driver cannot follow the hwmon `device` link out of the directory, so the POWER-Z reader's USB serial is not read in driver mode and its identity has no serial.

**The `serial_listen` link and `subscribe` as built (step 5, the radar).** `sawd` opens the radar's port read-only (`sawbones-serial`'s `ListenPort`), reads it itself and forwards what it read as `link_data`; a `serial_listen` link has no write at all, so a `link_call` that writes on it is refused (and counts toward withholding) whatever the manifest lists and whatever the safety table says, and the radar's manifest lists no write frame. After `open`, `sawd` sends `subscribe` with the manifest's channels and about one report per poll period (the poll rate, from 1 to 20 a second), and the driver sends `observations` events, each checked against the manifest on arrival. A poll then returns the newest observation of each channel since the last poll, as the in-process reader returned its latest report. Silence and noise are not driver faults. `sawd` asks the driver for its `health` at each poll: more timeouts than at the last poll (silence after frames) is a `Timeout`, more malformed frames and no good one is `Malformed`, a quiet line is a quiet poll, and a read of the port that failed is `Absent` (the device node is gone) or a link error. None of them kills the driver, so the host withholds a silent radar as `Silent` and a noisy one as `Noise`, keeps the one reader and serves again when frames do, exactly as before. A missed deadline or an exit is a process fault, counted and restarted with the back-off. A channel with no unit in the manifest (a flag, a level, a count) takes only an observation with no unit.

**The serial taps as built (step 6).** A `serial_tap` entry with the six `driver_*` keys runs as `saw-driver-serial-tap` on a `serial_listen` link, with no protocol change. `sawd` reads the port read-only and writes the capture file itself, from the raw bytes it read and before it hands them on, with the same bounded writer as before (`sawbones-capture`, a new crate split out of the tap crate so the daemon links no decoder). The program has no file access: it decodes the Modbus RTU and JBD frames in the `link_data` it is given and answers `read` with two counters, `frames_crc_ok` and `unframed_runs`. `max_seconds`, `max_bytes` and the `capture_state` stay in `sawd`: the daemon cuts the last read to land on the byte cap and reads nothing more after a cap or a failed write, so the file and the program's counters end together. The host's other counters (`bytes`, `chunks`, `quiet_reads`, `file_bytes`, `last_byte_unix_s`, `capturing`) are made by the daemon from its own reads. Two small differences from the in-process tap: `quiet_reads` counts the daemon's link reads that heard nothing, so it runs faster, and the read cap counts reads that heard something.

Because `sawd` read the bytes, it can check that an observation's raw bytes, and the identity a driver reports at `open`, are bytes it actually read from that link.

### 3.2 Writes

The meter matters most: its SCPI port can switch it into a current or resistance function, which the owner has ruled the agent must never do (DECISIONS, 2 and 3 December). Today the reader enforces that in its own code. With an untrusted driver the rule moves into `sawd`, as reviewed data rather than driver code:

1. **A safety table per family**, kept with `sawd` under `standards/` (a protected path, so a change needs the clean-room review and the owner), and covered by the owner's signature on the configuration. For SCPI meters it lists the commands that apply a stimulus or reach one indirectly, normalised for case and for short and long forms: `CONF` and `MEAS` with `RES`, `FRES`, `CONT`, `DIOD`, `CAP` or `CURR` (a query such as `MEAS:RES?` switches the meter too), `*RST`, `*RCL`, `SYST:PRES` and `CAL`. `sawd` refuses these whatever any manifest says. It also marks which frames are pure queries. **A family with no table gets no writes at all.** For a family this repository does not ship, a table is added to `standards/` and registered in `sawd` (a rebuild); it is reviewed data, never driver code, and the driver's manifest names it (section 4, `safety`).
2. **The manifest's write list** (section 4) can only make things stricter: a frame must be on it, and its effect class there can raise a class but never lower the table's.
3. **Frames are built by `sawd`.** A manifest entry is a fixed command with typed slots (an enumerated word or a bounded integer); `sawd` writes the slot values itself, adds the line ending, and refuses `;`, `\r`, `\n` and anything outside printable ASCII, so one frame cannot carry two commands.
4. **Bound to an `invoke`.** Outside a running `invoke`, only frames the table marks as pure queries pass. Any other write carries the `id` of the running `invoke` and is journalled against it, so a driver cannot change a setting on its own.
5. Three refused writes withhold the instrument.

Stated limits. A range command means a different range in each function (`RANGE 3` on volts is not `RANGE 3` on ohms), so a frame has no single fixed effect: `sawd` classes a range change by the dial position, as the host does today (#332). The dial position comes from the meter's reply, which `sawd` now reads itself; the driver parses it, and `sawd` can check that the parse matches the raw bytes for the families it has a table for. The read-back after every change stays (DECISIONS, 3 December, "Meter changes by the agent").

## 4. The manifest

JSON, admitted with the driver, hashed with it, and shown to the agent through `describe` as outside text. In the design's words it is "the agent-readable datasheet"; for an MVP driver it carries:

- `driver`: name (`vendor.family`), version, protocol version range, licence, source repository and commit.
- `families`: the models it serves, and how `probe` tells them apart.
- `links`: the link kinds it needs (section 3).
- `channels`: name, quantity, unit (from the vocabulary), range, resolution, accuracy where known.
- `settings`: each setting and value it accepts through `invoke`, with its `ConfigEffect` (`instrument_only` or `applies_stimulus`).
- `writes`: for a `serial` link, the frames it may ask for, each a fixed command with typed slots, its effect class and the setting it implements (section 3.2). It can only narrow what the family's safety table allows.
- `sysfs` and `commands`: the attribute names, command lines and object paths it may ask for.

Names (driver, channels, settings) follow `[a-z0-9_.]{1,32}`, versions `[0-9a-z.+-]{1,32}`; everything else in the manifest is outside text.
- `failure_modes`: symptom, likely cause and check, written for an agent.
- `capabilities` (optional, default none): a closed list of what kind of instrument this is, so `sawd` can key a behaviour on the manifest instead of a configured kind: `capture` (listen-only counter or capture tap), `listen_quiet` (silence and noise are reported as such, not as a fault), `dial` (reports a function dial), `energy` (`voltage_channel`, `current_channel`) and `joint` (`tip`, `setpoint`, `heater`), the last two naming channels the manifest declares. Each appears at most once; an unknown capability, an undeclared or badly named channel, or a duplicate refuses the manifest. A capability carries no write permission: it never adds or widens a frame, command, setting or effect class. A manifest without the field parses as before and keeps its bytes and hash. `sawd` does not read the field yet (#534).
- `safety` (optional, default none): the name of the family's write-safety table, `[a-z0-9_.]{1,32}`. The tables are built into `sawd` from the reviewed files under `standards/` and the name only picks one (today `scpi_meter` for a `serial` link, `bluez_gatt` and `passive_net` for a `command` link); a new table needs a `sawd` rebuild. A missing name, or one `sawd` does not know, means no writes and no commands at all. A manifest that names a table for a link kind it does not declare is not admitted. The name is part of the manifest, so the owner sees it through the signed manifest hash. A manifest without the field parses as before and keeps its bytes and hash. Decided 6 December (DECISIONS).

`sawd` derives the setting classes from the manifest, not by asking the driver, so `effect_of` is no longer driver code.

The configuration's `kind` is a free family name, `[a-z0-9_.]{1,32}`, not a closed list (#534 step 9b.5). The built-in names map to the readers `sawd` still carries. Any other name is a third-party family and is refused unless its entry carries all six `driver_*` keys; it takes no endpoint key but the two generic ones below (`line` without `port`, `discover`, `sys_root`, `proc_root`, `address`, `adapter`, `interface`, `net_root`, `max_seconds`, `max_bytes`, `temp_unit`, `open_resets_device`, `mark`, `role`, `power`, `power_declared`, `mark_set` are all refused), is never a tap, has no energy and no port mark, and writes only what its manifest's safety table allows. The family is written to the signed canonical text on the same `kind` line as before, so every existing signature still verifies.

**Generic endpoint keys (#534 step 9b.6).** A third-party family says where its device is with a closed set of two optional keys, and `sawd` needs no code for a new family. `port` (an absolute path, with an optional `line` such as `115200-8N1`, default `115200-8N1`) is the serial device; `sysfs` (an absolute directory) is the device directory. The host opens exactly the links the admitted manifest declares, each from the key that matches it, and refuses every mismatch (the instrument does not open, and the reopen backoff is the normal one): a `serial_listen` link needs `port` (the link is named `port` and is read-only). A third-party family may only listen on a serial port until owner port marks cover it: serial sending is gated by the owner's port marks, a third-party family has none, so a manifest that declares a `serial` link is refused, and so is one whose `safety` names a table written for a serial link (such as the meter's), so no serial safety table is ever borrowed. A `sysfs` link needs `sysfs` (named `device`), a directory that must be under `/sys/` (refused at configuration parse and again at open); a `command` link is held (named `command`) only if the manifest's `safety` names a command table, and the host names no program for it, so nothing runs through it yet; a `none` link needs nothing. A key with no link to use it is refused: no unused device access. A generic `port` is also checked with every other serial instrument's port: one port is one instrument, so it may not equal a tap's, the meter's, the radar's or another third-party instrument's. The instrument gets only the capabilities its manifest declares, no settings and no dial, and no port mark (the canonical text says `mark none`). The canonical text adds `port`, `line` (written out, with its default if the file gave none) and `sysfs` lines, in that order and only when present, after the `driver_*` lines; the canonical text of every built-in kind is unchanged.

## 5. Admission, discovery and hot attach and detach

**Installed.** A driver is a directory: `drivers/<name>/<version>/` holding the executable and `manifest.json`, under a root that only the install path can write (the access kit's "install a verified build" command). Names and versions follow the patterns in section 4, so a path cannot leave the root. Only **static executables** are admitted until a hash that covers an interpreter and its imports is specified.

**Admitted.** The configuration the owner signs (`saw.toml`) carries a serial that only goes up (an older signed configuration is refused, so it cannot re-admit an old driver), and lists each admitted driver by name, version and SHA-256 of the executable and of the manifest, and each instrument names its driver. Nothing runs that the signed configuration does not name. This is today's rule that configuration takes effect only when the owner has signed it (DECISIONS, 3 December), applied to code. First-party drivers are built in CI with a provenance attestation; a third-party driver is admitted the same way, by its hash, and needs no signature of ours.

**Attach.** When `sawd` loads a newly signed configuration (on its own or by the limited shell's reload command), it compares instruments by id:

- New instrument: open the executable once, hash those bytes, copy them into a sealed memory file and start that (never the path, so nothing can swap the file between check and start); read the manifest once, hash that buffer and parse the same buffer. Then `hello`, `describe` (must equal the admitted manifest byte for byte), `probe`, `open`, then serve.
- Removed instrument: stop polling, `close` with a deadline, then kill. Its id stays in the inventory as `detached`, with its last values stale, until the store's retention removes them.
- Same instrument, new driver version: stop giving the old process link data and link calls, start the new one, `open`, check the identity matches the pinned one, then retire the old one; two processes never share a link. If the new one fails, the old one is given the link back and the reload reports why. A new version whose write list, commands or links grew is flagged in the reload report and the journal as a widening, so the owner sees it when signing and does not only see a new hash.

No restart of `sawd`, and the MCP connection stays up. A device unplugged and replugged is not a detach: the driver reports `absent` and the existing reopen logic applies.

**How a reload is asked for and what it takes (#534).** `sawd reload --state-dir DIR` run as the daemon's own user, leaves a one-line request in the state directory; the daemon answers in `reload.report` there, and the command prints it and exits 0 only if the reload was applied. There is no signal handler (the workspace forbids `unsafe` and carries no signal crate). A reload does the checks in this order, and a refusal changes nothing: the file is read; the principals must be the ones running; its `config_serial` must be strictly above the running one (a replay is refused, even one with a valid signature); what it changes is planned; the owner's signature is verified exactly as at start; only then is anything touched. A reload applies **only** added, removed and driver-swapped instruments. A change to anything else (the pairs, nodes, limits, time source, bench id, principals, or an instrument's settings beyond its driver) is refused with a "restart needed" reason: that code reads those once at start, and the smallest correct rule is to say so rather than apply half. The `[daemon]` table (socket, connection limits) is not part of the signed text and is read at start only. The unit has no `ExecReload=` line: `ci/check_systemd_unit.sh` (a protected path) sets aside only the missing-binary complaint for `ExecStart`, so adding one is a guarded change for the owner. The shell command for the limited shell (`saw-ctl reload`) is not added here: it needs a change to the protected `ci/agent-boundary.json`.

The daemon runs the reload on its one bench thread, so it never overlaps an `invoke`: a detach waits for the one in flight by construction. The host's instrument list only grows: a detached instrument keeps its place as a tombstone with its last values, so the energy totals, the joint watches and the held readings keyed by place stay valid, and a later attach with the same id takes the place back.

**Journal.** Every attach, detach, version swap and crash is a journal entry with the driver's name, version and hashes. Each reading's provenance names the driver version that produced it.

## 6. What the agent sees (MCP)

The tool list does not change when drivers come and go: the design's meta-tools (`inventory`, `describe`, `read`, ...) take an instrument id. Tool-definition cost stays flat (module standard, "Two shape decisions").

- `inventory` lists every instrument with its driver name and version and a state: `starting`, `serving`, `withheld` (with the existing reasons), `restarting` or `detached`. It carries an `inventory_epoch` that goes up on every attach, detach or swap.
- `describe` returns the admitted manifest, marked as outside text.
- `orient` shows the epoch, so an agent knows its picture is current; `wait_for` can wait for the epoch to change.
- A handle, plan or hold that names a detached instrument is answered with the refusal code `instrument_detached` (in [closed-vocabularies.md](closed-vocabularies.md)). A detach waits for an in-flight `invoke` to finish or reach its deadline.

## 7. Safety: drivers are untrusted

A driver is treated like a plugin (THREAT-MODEL, plugin ring: "A decoder or driver that lies, loops, leaks or asks for too much"). What it can do is bounded by what `sawd` lets through, not by its good behaviour:

1. **No device at all.** `sawd` holds every device and passes bytes (section 3). Writes pass the safety table, the write list, the binding to an `invoke` and the policy engine.
2. **No say in trust.** Observations have no tier; cross-checks and tiers stay in `sawd`.
3. **Cannot bypass the interlock or bus guard.** Those sit in firmware and in `sawd`'s path to the wire, below any driver. A driver never holds a descriptor that writes to a bus the bus guard covers.
4. **Outside text.** Everything a driver sends beyond the restricted names of section 4 (identity, logs, manifest text, failure modes) is `WorldText`, and reading it sets the latch the same way reading any outside text does.
5. **Bounded.** Frame size, rate, queue, deadlines and the restart back-off bound what a looping or flooding driver costs.
6. **Its own user.** Drivers run as a dedicated user, `saw-driver`, in no group, with no access to devices, to `sawd`'s state directory, store, journal, configuration or keys, and unable to signal or trace `sawd` (a different user). `sawd` runs with `NoNewPrivileges`, so it cannot switch users itself: a small root spawner service, reachable only by `sawd`'s user, takes a sealed executable and starts it as `saw-driver` and nothing else, and hands back the pipes. **This is required before the first real driver (step 2), not later.**
7. **Sandboxed, in two stages.** At start: empty environment, an empty working directory, every descriptor but the pipes closed (`close_range`), `PR_SET_PDEATHSIG`, not dumpable, `no_new_privs`, a cgroup with `memory.max`, `pids.max` and `cpu.max` (not `RLIMIT_CPU`, which would kill a healthy long-running driver), and a broad seccomp filter that refuses sockets, `ptrace`, `process_vm_*`, `io_uring_*`, `userfaultfd`, `perf_event_open`, `bpf`, `keyctl`, mounts, module loading, `kexec`, `personality`, `unshare`, `setns` and namespace flags to `clone`. After its own start-up the driver installs a tight allow-list (read and write on its pipes only, no `openat`, no `execve`); the Rust SDK does this for it, and `sawd` refuses a driver whose `/proc/<pid>/status` does not show the second filter after `hello`. Landlock is absent from the Pi 5 kernel's default configuration and is not relied on.

## 8. The driver kit

So others can write drivers:

- `sawbones-driver-protocol`: the message types, framing and limits, shared by `sawd` and Rust drivers, fuzzed in CI like every other parser of outside input.
- `sawbones-driver-sdk`: a Rust library that runs the loop, so a driver implements the existing `Instrument` and `Configurable` traits and nothing else. Today's readers become drivers by wrapping them.
- A conformance suite, `sawbones_driver_host::conformance::run(driver, manifest_bytes, rig)`, that starts a driver as a plain child (empty environment, empty working directory, no launcher, no spawner), speaks the protocol to it with the real link broker answering its link calls, and reports named checks, each pass or fail with a reason: `manifest_valid`, `driver_starts`, `handshake_hello` (a `hello` reply of the right major, naming the manifest's driver and version), `handshake_manifest` (`describe` equals the manifest file byte for byte, which is what admission hashes), `stage2_sandbox` (the driver's own seccomp filter is on, Linux), `probe_and_open` (present, and an identity for the instrument asked for), `poll_deadline` (three reads answered inside the 2 s deadline they carry), `channels_declared` (every observation on a declared channel, with the declared quantity and unit and a value in range, as the supervisor checks it), `link_ops_declared` (every link call is a write frame, sysfs attribute or command the manifest lists, on a link of the matching declared kind, and nothing that changes state outside an `invoke`), `health_answers`, `close_verb` (acknowledged, then exit within 2 s), `exits_on_stdin_close` (exit within 2 s), `malformed_length` and `malformed_json` (exit within 2 s, or for a bad body refuse it and keep answering; never hang), and `stdout_framed` (nothing on standard output but whole, valid frames, and no reply to an id that was not asked; standard error is free). It never sends `invoke` or `subscribe`, and it does not run stage 1 of the sandbox; the supervisor's own tests cover those. CI runs it against every first-party driver in `--sim` mode (`crates/sawbones-driver-host/tests/conformance.rs`) and against deliberately bad sim behaviours, which it must catch. A driver passes it before it is admitted.
- The suite as a program for third-party authors: `saw-driver-conformance --driver <path> --manifest <path> [--arg A]... [--setting K=V]... [--link NAME:KIND]... [--serial-bytes FILE]`. It prints one line per check and exits 0 only if all pass. It can offer only links that need no device: a `command` link with no program allowed, a `sysfs` link over a temporary directory holding every listed attribute empty, a `serial_listen` link fed by the bytes file (or none). A driver that needs a writable `serial` link or real values is run with its own simulation flag (`--arg --sim`), or through the library with a scripted link.
- A guide for driver authors, with the OWON driver as the worked example.

## 9. Migration plan

One family per pull request, each with its finish line. Every step runs its tests on GitHub's free runners only.

| Step | What lands | Finish line |
| --- | --- | --- |
| 0 | This contract and the DECISIONS row. | Owner has read it; security review done. |
| 1 | `sawbones-driver-protocol`, `sawbones-driver-sdk`, the root spawner and the `saw-driver` user, and the driver supervisor in `sawd`: spawn from a sealed copy, both sandbox stages, framing, non-blocking pipes, deadlines, restart, link brokering, a proxy that implements today's `Instrument` and `Configurable` for the host loop, and a sim echo driver for tests. Fuzz target for the frame parser. | A sim driver attaches, serves, crashes, restarts and detaches under CI; the host loop is unchanged. |
| 2 | **The OWON XDM1241 driver** (`saw-driver-owon-xdm`) wrapping `sawbones-xdm1241`, its manifest with the write list, the SCPI meter safety table in `standards/`, `sawd`'s write checks (3.2), and removal of `sawbones-xdm1241` from `sawd`'s dependencies. | The meter's existing tests pass through the driver in sim mode; a frame outside the write list is refused in a regression test; `sawd` no longer links the meter crate. **Must land before the hardware arrives (8 to 12 December).** |
| 3 | Signed-configuration reload without restart: attach, detach and version swap; inventory states and `inventory_epoch`; `instrument_detached`. | Attach and detach of the sim driver on a running `sawd` under CI, with the MCP session kept. |
| 4 | hwmon and IIO sensors in one driver: POWER-Z KM003C, SHT45, DS18B20, DHT22, KXTJ3. | Their crate leaves `sawd`. |
| 5 | LD2410C radar (`subscribe`). | Ditto. |
| 6 | Listen-only serial taps (capture through `sawd`'s bounded writer). | Ditto. |
| 7 | Pinecil over Bluetooth (`command` link to `busctl`); the soldering-joint watch moves to `sawd` as a generic analysis over declared channels. | Ditto. **Built (`saw-driver-pinecil`, `sawbones-joint`, `sawbones-devargs`):** the `command` link is implemented in `sawd` (`CommandDecl` in the manifest: a program name, an argument template with typed slots, fixed values the daemon holds such as the device's object path, an effect class, an output cap and a deadline; no shell, a cleared environment, no stdin). The safety table is `standards/driver-safety-bluez-gatt.toml`: it allows the object list, a characteristic read on the configured device, and `Connect` on it (class `link`), and refuses every write, `Set`, pairing, scan and disconnect whatever a manifest says. The joint watch reads the driver's `tip`, `setpoint` and `heater` observations. Not yet run against a real iron. |
| 8 | Pi health and network checks. | Ditto. **Built (`saw-driver-brain`, `saw-driver-netcheck`, `sawbones-usb`):** the brain reads `/sys` and `/proc` through two tree-reading `sysfs` links (a manifest `sysfs` entry may now be a relative path of plain names, at most six parts, and only a link made as a tree takes one; the read is still `openat2` with `RESOLVE_BENEATH` under the root and the list is the manifest's), and finds its hwmon nodes by looking at `hwmon0` to `hwmon15` because a link cannot list a directory. The USB inventory stays in the daemon (`sawbones-usb`). The passive network check reads the interface's own directory through a `sysfs` link and runs one command, `ethtool -S <interface>`, on a `command` link with the interface fixed by the daemon; `standards/driver-safety-passive-net.toml` allows that one shape and refuses every other `ethtool` call, so the check never sends a frame and never drops a link. The acting checks (cable test, `iperf3`, an active Wi-Fi scan) are not part of the driver. Not yet run on the real board. |
| 9 | Remove the reader enum (`Kind`) and the reader-specific traits (`MeterReader`, `IronReader`, `TapReader`) from `sawd`; a CI check that `sawd`'s dependency tree holds no driver crate; the conformance suite and the authors' guide. | `cargo tree -p sawd` shows no instrument crate, enforced in CI. |
| Later | The Solar Assistant MQTT reader as a driver once the owner decides on it; WebAssembly as a second driver runtime. | |

**Coordination.** The rename lane's stage 3 (`saw-bench` to `sawd`, `bench_id` to `unit_id`) touches the same host crate. New code here goes into new crates, and edits to the host crate stay small; whichever of step 1 and stage 3 is ready first lands first, and the other rebases. The `invoke_safe` lane (#518) is unaffected until a driver carries an action other than its own settings.

## 10. Security review

One review by the strongest model, 5 December, before any code. It found six blockers, all folded in above: the driver author wrote its own effect classes (now a reviewed safety table in `sawd`, which a manifest can only tighten); a read-only tty descriptor still allows ioctls that change the device (now no descriptor reaches a driver); the seccomp deny-list left `open`, `kill`, `/proc/<pid>/mem` and `io_uring` open to a driver running as `sawd`'s user (now a separate user, required before step 2, and a wider refused list); the plugin host's sandbox cannot be applied before `exec` as written (now two stages, checked by `sawd`); the executable could change between hash and start (now a sealed copy, static executables only); and a driver could write when nobody asked (now bound to a running `invoke`). The should-fix items (slot syntax, two processes on one port, replay of an old configuration, the `busctl` write path, unmarked text, a driver stalling `sawd`) and notes are folded in too.
