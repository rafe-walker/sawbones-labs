# Writing a driver for the S.A.W.: an author's guide

For an outside developer who wants the S.A.W. (the `sawd` daemon) to read an instrument family this repository does not ship. It describes the code as it is on this branch. The rules and their reasons are in [driver-contract.md](driver-contract.md); this guide says how to work within them. If the two disagree, the code and the contract win over this guide. The Rust SDK is marked PROVISIONAL in its own header, so expect it to change.

## 1. What a driver is, and what it never gets

A driver is an executable that serves one family of instruments. `sawd` starts one driver process per configured instrument and talks to it over stdin and stdout. The driver does not open the device. `sawd` opens it, reads it, and passes the bytes along; the driver parses them and reports observations. Everything a driver says is untrusted data (contract sections 3 and 7).

What a driver never gets:

- **A device descriptor.** Not even a read-only one, because a read-only tty still accepts ioctls that change the baud rate or reset a board. It gets bytes (`link_data`) and a small set of requests it can make of `sawd` (`link_call`).
- **A say in trust.** It cannot name a trust tier. Only `sawd` turns an observation into a reading.
- **Write access of its own.** A write is a named frame from the manifest with typed slot values; `sawd` builds the bytes and checks them against a safety table.
- **Files, sockets, new processes.** It runs as the unprivileged user `saw-driver` in no group, started by a root spawner from a sealed in-memory copy (`memfd`) of the executable, never from a path. Stage 1: empty environment, empty working directory, all descriptors but the pipes closed, a cgroup with memory, process and CPU limits, and a broad seccomp deny filter. Stage 2: after start-up the driver installs a tight allow-list (read its input pipe, write its output pipe and stderr, no `openat`, no `execve`). `sawd` refuses a driver whose `/proc/<pid>/status` does not show the second filter after `hello` (contract section 7).

The Rust SDK installs stage 2 for you. A driver in another language must install its own seccomp allow-list, or it will be refused.

## 2. The protocol at a glance

Source: `crates/sawbones-driver-protocol` (`frame.rs`, `message.rs`). The current version is 1.0 (`PROTOCOL_MAJOR`, `PROTOCOL_MINOR`).

**Framing.** A 4-byte big-endian length, then that many bytes of UTF-8 JSON. The largest frame is 64 KiB (`MAX_FRAME_BYTES`); a longer length is a protocol fault and the driver is killed. Unknown fields are refused everywhere (`deny_unknown_fields`). stderr goes to a bounded log that `sawd` treats as outside text.

**From `sawd` to the driver** (`HostFrame`, tagged by `type`):

- `request`: `id` (u64), `deadline_ms`, and a `body` tagged by `verb`.
- `link_data`: `link` (the link's name) and `data`, the bytes `sawd` read, as lowercase hex text.
- `link_result`: `call` and a `result` (`written`, `data`, `ran`, `refused` or `failed`).

**From the driver to `sawd`** (`DriverFrame`, tagged by `type`):

- `reply`: the `id` of the request and a `body`. Every request gets exactly one reply.
- `observations`: unsolicited, after `subscribe`.
- `log`: bounded outside text.
- `link_call`: `call` (your id), `link`, `invoke` (the id of the running `invoke`, or null) and a `request` tagged by `op`: `write` (a manifest frame and its slot values), `read_sysfs` (an attribute name) or `run_command` (a manifest command and its arguments).
- `bye`: the driver is exiting.

**The verbs**, in the order `sawd` uses them: `hello` (you choose a protocol version and report your name, version and models), `probe` (a cheap check, answer `present`, `absent` or `unsupported`), `open` (instrument id, links, operator settings; you reply with the identity the device gave), `describe` (reply with the manifest text exactly as admitted), then `read` (zero or more observations), `invoke` (change one of the instrument's own settings), `subscribe` (channels and a maximum rate; observations then arrive as events), `health` (your counters) and `close`. A driver that does not know a verb answers `unsupported`. Errors use `WireError` (`absent`, `timeout`, `rejected`, `malformed`, `identity_changed`, `io`, `unsupported`, `invalid_id`), which mirror the daemon's own instrument errors.

**Faults.** A missed deadline, a malformed frame, a reply to an unknown id, an oversize frame or an exit counts against the instrument. After enough failures the instrument is withheld, the process is killed and `sawd` restarts it with a doubling back-off. A restarted driver must report the identity `sawd` pinned at first open, or the instrument stays withheld.

## 3. Writing the manifest

The manifest is JSON, hashed with the driver and shown to the agent as outside text. It is parsed by `Manifest::parse` in `manifest.rs`, which refuses unknown fields and anything that breaks a rule below. Keep it under 24 KiB (`MAX_MANIFEST_BYTES`).

| Field | Required | Rules |
| --- | --- | --- |
| `schema` | yes | Must be `1`. |
| `driver` | yes | `name` matches `[a-z0-9_.]{1,32}` (convention `vendor.family`); `version` matches `[0-9a-z.+-]{1,32}`; `protocol_min` and `protocol_max` as `{major, minor}` with min not above max; `license`, `source_repository`, `source_commit` as text up to 256 bytes each. |
| `families` | yes | 1 to 32 entries of `{model, probe}`: text, up to 128 and 256 bytes. `probe` says how the model is told apart. |
| `links` | yes | Any of `serial_listen`, `serial`, `sysfs`, `command`, `none`. See sections 5 and 6 for what a third-party family may use. |
| `channels` | yes | Each: `name` (`[a-z0-9_.]{1,32}`, unique); `quantity` (from the shared vocabulary in `sawbones_instrument::vocab`: `volt_dc`, `curr_dc`, `temp`, `humidity_relative`, `power`, `distance`, `freq`, `count`, `flag`, `level` and others); `unit` (optional, also from the vocabulary: `V`, `A`, `°C`, `%`, `m`, `Hz` and others; leave it out for a flag, level or count); `min` and `max` as plain decimal text; `resolution` and `accuracy` as text up to 128 bytes. `alternatives` (up to 16) lists further quantity and unit pairs for a channel whose quantity follows the instrument's function. |
| `settings` | yes (may be `[]`) | Each: `name` and `values` of `{value, effect}` where `value` is 1 to 32 bytes of `A-Z a-z 0-9 _ . -` and `effect` is `instrument_only` or `applies_stimulus`. |
| `writes` | no | Frames for a `serial` link (not available to third-party families, section 6). |
| `sysfs` | no | Attribute names for a `sysfs` link: plain names, or a relative path of up to 6 plain names (1 to 96 bytes; each name 1 to 64 bytes of letters, digits, `_ . : -`; no `.`, `..`, separators at the ends). At most 256 entries, unique. |
| `commands` | no | At most 16 command lines for a `command` link. Third-party families cannot use them today (section 6). |
| `failure_modes` | no | Up to 64 entries of `{symptom, cause, check}`, each up to 256 bytes, written for an agent. |
| `capabilities` | no | A closed list, section 4. |
| `safety` | no | The name of a safety table, section 6. Most third-party families leave it out. |

A minimal complete manifest for a hypothetical listen-only serial temperature sensor that sends a frame by itself and answers nothing:

```json
{
 "schema": 1,
 "driver": {
  "name": "acme.probe",
  "version": "0.1.0",
  "protocol_min": {"major": 1, "minor": 0},
  "protocol_max": {"major": 1, "minor": 0},
  "license": "Apache-2.0",
  "source_repository": "https://example.invalid/acme/saw-driver-acme-probe",
  "source_commit": "0123abc"
 },
 "families": [
  {"model": "Acme TP-1 serial probe", "probe": "none: the probe streams frames by itself; a well-formed frame is the only evidence"}
 ],
 "links": ["serial_listen"],
 "channels": [
  {"name": "temperature", "quantity": "temp", "unit": "°C", "min": "-40", "max": "125",
   "resolution": "0.1 degree", "accuracy": "to verify on the real probe"},
  {"name": "frames_ok", "quantity": "count", "min": "0", "max": "4294967295",
   "resolution": "1", "accuracy": "exact"}
 ],
 "settings": [],
 "writes": [],
 "sysfs": [],
 "commands": [],
 "failure_modes": [
  {"symptom": "No reading arrives although the port is open",
   "cause": "Unpowered probe, TX not wired to the adapter's RX, or the wrong port in the configuration",
   "check": "Check power and the wire, then that the configured port is the probe's adapter."}
 ]
}
```

What `sawd` does with it: it derives setting classes from the manifest, not from your replies. Each observation is checked against it: the channel must be declared, the quantity and unit must be the declared ones (or one of the channel's `alternatives`), and the value must be within `min` and `max`. An observation that fails is dropped and counted. A channel with no `unit` takes only observations with no unit. Observation names reach the agent as `<instrument id>/<channel>`.

`describe` must return the manifest text byte for byte as admitted. The SDK does this if you give it the same string you hashed. The first-party drivers use `include_str!("../manifest.json")` and a `--print-manifest` flag so an install can hash exactly what the driver will say.

## 4. Capabilities

`capabilities` is a closed list of what kind of instrument this is. Each may appear once; an unknown one, a duplicate, or one that names an undeclared channel refuses the manifest. A capability never grants a write or widens a safety table. What each changes in the host (`host.rs`, `wait.rs`, `capture.rs`, `joints.rs`):

- `capture`: a listen-only counter or capture tap. The host keeps it out of conditions, pairs and waits, and does not poll it like a meter.
- `listen_quiet`: silence and noise are reported as such, not as a fault. The host withholds a silent source as `Silent` and a noisy one as `Noise`, keeps the reader, and serves again when frames return. This is what a streaming sensor (the radar) wants. You report silence and noise through `health` counters (timeouts, malformed frames), not by failing.
- `dial`: the instrument reports a function dial (a meter's measuring function). It needs a `serial` link and settings, so it does not fit a third-party family today.
- `energy` (`voltage_channel`, `current_channel`): energy can be integrated from two declared channels. The contract says a third-party family has no energy (section 4); the manifest still parses it.
- `joint` (`tip`, `setpoint`, `heater`): a soldering-joint watch over three declared channels.

For the listen-only sensor above, `listen_quiet` is the useful one: add `"capabilities": [{"kind": "listen_quiet"}]`.

## 5. Links and the configuration

A third-party family is configured with a free `kind` name in `saw.toml` (section 8). The family's endpoint is one of two generic keys, and `generic_plan` in `crates/sawbones-mvp-host/src/readers.rs` matches them to the links your manifest declares. It opens exactly the links you declare, each from the matching key, and refuses every mismatch (the instrument does not open and retries with the normal back-off):

| Manifest link | Config key | Link name your driver sees | Rules |
| --- | --- | --- | --- |
| `serial_listen` | `port` (absolute path), optional `line` such as `115200-8N1` (default `115200-8N1`) | `port` | Read-only. `sawd` opens the port, you get `link_data`. There is no way to write. |
| `sysfs` | `sysfs` (absolute directory) | `device` | The directory must be under `/sys/` (refused at configuration parse and again at open). You may read only attributes on your manifest's `sysfs` list, and a third-party `sysfs` link takes plain attribute names only (a relative path such as `a/b` is for first-party links and is refused at run time). |
| `command` | none | `command` | Held only if `safety` names a command table; `sawd` names no program for it, so nothing runs through it yet. |
| `none` | none | none | A driver that only computes. |
| `serial` | | | Refused for a third-party family (section 6). |

More rules, all in `generic_plan` and `config.rs`:

- A key with no link to use it is refused: `port` with no serial link, or `sysfs` with no `sysfs` link, and `line` without `port`.
- A generic `port` may not equal any other serial instrument's port (a tap's, the meter's, the radar's or another third-party instrument's): one port is one instrument.
- A third-party instrument takes no other endpoint key. `discover`, `sys_root`, `proc_root`, `address`, `adapter`, `interface`, `net_root`, `max_seconds`, `max_bytes`, `temp_unit`, `open_resets_device`, `mark`, `role`, `power`, `power_declared` and `mark_set` are all refused.
- It gets no port mark (the canonical text says `mark none`), no settings and no dial beyond what the manifest declares, and it is never a tap.

Reading a sysfs link: `ProtocolSysfs` in the SDK sends one `read_sysfs` `link_call` per attribute. `sawd` refuses a name not on your list and counts the refusal; it reads with `openat2(RESOLVE_BENEATH)` under the directory, fails a file longer than 4096 bytes (never a value cut short), and answers `failed` with the word `absent` when the attribute does not exist. A link cannot list a directory, so a driver that must find nodes (such as `hwmon0` to `hwmon15`) probes by name.

## 6. Writes and safety tables

A third-party family gets **no writes**. This is the owner's decision of 6 December 2026 (contract section 4, `safety`), and it is enforced in code:

- A manifest that declares a `serial` link is refused: serial sending is gated by the owner's port marks, and a third-party family has none (`generic_plan`).
- A manifest whose `safety` names a table written for a serial link (`scpi_meter`) is refused, so no serial table is ever borrowed.
- A `command` link works only if `safety` names a command table, and no program is wired for third-party families yet.
- A `safety` name that is unknown to `sawd`, or an absent one, means no writes and no commands at all.
- A manifest that names a table for a link kind it does not declare is "not admitted" (`readers.rs`).

So a third-party driver today is a **reader**: `serial_listen`, `sysfs` or `none`. Leave `writes` and `commands` empty and `safety` out. A frame or command in a manifest still must pass the family's table, and with no table it passes nothing.

If your family needs writes, the path is a code change, not a driver change. Tables are reviewed data under `standards/` (a protected path: it needs the label `guards-change` and a clean-room review), registered by name in the closed registry in `crates/sawbones-driver-host/src/safety.rs` (one `REGISTRY` line and a builder), and compiled into `sawd`, so `sawd` must be rebuilt. The three tables today are `scpi_meter` (serial), `bluez_gatt` and `passive_net` (both `command`). A manifest's write list can only make a table stricter: a frame must be on both, and its effect class can raise the table's, never lower it. Writes are also tied to a running `invoke`: outside one, only frames the table marks as pure queries pass, and three refused writes withhold the instrument. A new serial family would also need owner port marks, which do not exist for third-party families.

## 7. Building with the SDK

The SDK is `crates/sawbones-driver-sdk`. All crates in this workspace are `publish = false`, so an outside Rust driver is built in a checkout of this repository (as a crate in the workspace, or with path dependencies on `sawbones-driver-sdk`, `sawbones-instrument` and `sawbones-reading`). A driver in another language speaks the protocol of section 2 directly.

The model is the one first-party drivers use. You implement the existing `Instrument` trait from `sawbones-instrument` (and `Configurable` if you have settings) and hand it to `sawbones_driver_sdk::run`:

1. `Instrument` needs `id()`, `kind()` (an `InstrumentKind`; the list is closed and non-exhaustive, so pick the closest, such as `SerialSensor` or `SysfsSensor`), `identify()` (the identity the device gave; everything the device says is outside text), `poll()` (a vector of `Observation`, possibly empty) and `health()` (your counters, which `sawd` reads at each poll).
2. Implement `Driver`: `open(ctx)` builds your instrument. `ctx.links` gives you the links by name: `listen("port")` for a serial-listen link (returns a `ProtocolListenLink`, which implements `ListenLink`), `sysfs("device", dir_name)` for a sysfs link. The optional `probe` defaults to `present`.
3. Return `Device::Plain(Box::new(reader))` for an instrument with no settings.
4. In `main`, call `run(DriverConfig { manifest: MANIFEST.to_owned(), stage2: true }, YourDriver)`. `run` parses the manifest (a bad one is an error before serving), serves the protocol until `close`, answers `subscribe` by polling at the requested rate and sending `observations` events, and installs the stage-2 sandbox. Set `stage2: false` only in tests of the daemon's own check.

The model to copy is `crates/saw-driver-ld2410` (about 230 lines): `manifest.json` held with `include_str!`, `LINK_NAME = "port"`, strict operator-setting parsing (unknown keys refused), a `--sim` flag and a `--print-manifest` flag. `crates/saw-driver-sysfs-sensors` is the `sysfs` example. Build the listen-only reader so it works on a stream of bytes of any length: the daemon forwards what it read, in whatever chunks it got.

**Build it static.** `sawd` admits only static executables: no program interpreter and no shared libraries. It reads the exact bytes it hashed and refuses anything else before the driver starts. The executable must also be a 64-bit little-endian ELF for the brain's machine (aarch64 on the Pi). A Rust driver on glibc builds static with `RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --target aarch64-unknown-linux-gnu -p <your crate>` (the `--target` matters: without it the flag also reaches build scripts and proc macros). The reason is that the hash in the signed configuration covers only the executable file. A dynamic executable would load libraries the hash never saw.

Keep observation values inside the manifest's `min` and `max`, use only the declared channel names, and make `poll()` return the newest observation per channel. A silent line is a quiet poll, not an error.

## 8. Testing

Per the project rule, tests run in GitHub CI, not on your machine. What exists to build tests from:

- **Unit tests against your own manifest.** The first-party drivers test that the manifest parses (`Manifest::parse`), declares the links they expect and no writes, that every observation of the sim input passes `ChannelDecl::accepts`, and that the reader serves exactly the declared channels and no others (see the tests at the end of `crates/saw-driver-ld2410/src/lib.rs`). Copy those.
- **A sim mode.** Contract section 1: every driver ships a sim mode that replays a recorded session, and CI runs drivers in sim mode only. First-party drivers take `--sim` (a recorded frame behind the same trait; `crates/saw-driver-ld2410/src/sim.rs`). Use synthetic bytes, never raw recordings of a real site.
- **The daemon's side.** `crates/sawbones-driver-host/tests/` runs real drivers under the real supervisor (`radar.rs` and `sysfs_sensors.rs` are the closest to a third-party reader), and `crates/sawbones-driver-host/src/simkit.rs` holds a sim driver manifest and misbehaving modes (crash, hang, flood, oversize frame, wrong manifest). `crates/sawbones-fakes` runs the real `sawd --config` path against pseudo-terminals and fake `/sys` trees, with fault injection.
- **Fuzzing.** The frame parser is fuzzed in CI; if your driver parses outside bytes, keep it total (no panics on any input).

- **The conformance suite.** `saw-driver-conformance` (built from `crates/sawbones-driver-host`) runs your driver as a plain child against the protocol: framing, deadlines, manifest checks, refusals, identity and close. Run it from a CI job:

  ```text
  saw-driver-conformance --driver target/release/saw-driver-acme-probe \
      --manifest crates/saw-driver-acme-probe/manifest.json \
      --link port:serial_listen --serial-bytes tests/sim-bytes.bin
  ```

  It prints one line per check and exits 0 only if all pass. It can offer only links that need no device: a `command` link with no program allowed, a `sysfs` link over a temporary directory holding every listed attribute empty, and a `serial_listen` link fed by the bytes file (or by nothing). If your driver needs real values, pass its own simulation flag with `--arg --sim`. Settings go in with `--setting K=V`. The library form is `sawbones_driver_host::conformance::run`, for a Rust test in the workspace.

## 9. Installing and admitting

**Layout.** On the brain, a driver lives at `/usr/local/lib/sawbones/drivers/<name>/<version>/`, holding the executable and `manifest.json`. `<name>` and `<version>` are the manifest's `driver.name` and `driver.version`, which match the name patterns of section 3, so the path cannot leave the root. Directories are root-owned, mode 0755; the executable is 0755 and the manifest 0644, so only root changes what is admitted.

**Hashes.** `driver_exe_sha256` and `driver_manifest_sha256` are the SHA-256 of the installed files, as 64 lowercase hex digits (`sha256sum`). `sawd` hashes the same files at start and at reload and refuses a mismatch. The manifest hashed is the file; it must be the text your driver answers `describe` with.

**The installer.** `deploy/brain/install-drivers.sh` installs the spawner, the `saw-driver` user (own group only) and each driver in this layout, and prints the six lines below with the sums. Its list of drivers is a fixed list of first-party binaries (`DRIVERS=` in the script), so it does not install a third-party driver. Until the script takes a list, a third-party driver is placed by hand in the same layout and ownership, and the sums are made with `sha256sum`. The script never edits `saw.toml`, never signs, and starts no driver (it does enable and restart the `saw-driver-spawn` service).

**The `saw.toml` entry.** A third-party instrument is an `[[instrument]]` with a free `kind` (`[a-z0-9_.]{1,32}`, not one of the built-in names `xdm1241`, `km003c`, `sht45`, `ds18b20`, `dht22`, `accel`, `ld2410`, `brain`, `pinecil`, `serial_tap`, `netcheck`) and **all six** `driver_*` keys. A kind that is not built in and lacks them is refused.

```toml
[[instrument]]
id = "probe1"
kind = "acme_probe"
poll_ms = 1000
port = "/dev/sawbones/probe1"      # absolute path; udev name
line = "115200-8N1"                # optional, this is the default
driver = "acme.probe"
driver_version = "0.1.0"
driver_exe = "/usr/local/lib/sawbones/drivers/acme.probe/0.1.0/saw-driver-acme-probe"
driver_exe_sha256 = "<64 lowercase hex>"
driver_manifest = "/usr/local/lib/sawbones/drivers/acme.probe/0.1.0/manifest.json"
driver_manifest_sha256 = "<64 lowercase hex>"
```

`driver` and `driver_version` must match the patterns of section 3 and the manifest; paths must be absolute; the hashes must be 64 lowercase hex digits. A `sysfs` family writes `sysfs = "/sys/..."` instead of `port`. `poll_ms` is optional (the host default is 1000, range 50 to 3600000). The canonical text that is signed adds the `driver_*` lines and then `port`, `line` (with its default written out) and `sysfs` lines.

**Signing.** The owner signs the configuration, not the driver (a driver needs no signature from this project, only a hash in the signed file). From `crates/sawbones-mvp-host/README.md`, "Signing the configuration":

```text
sawd config canonical /etc/sawbones/saw.toml > saw.toml.canonical
sawd config diff /etc/sawbones/saw.toml --state-dir /var/lib/sawbones
ssh-keygen -Y sign -n sawbones-config -f <config key> saw.toml.canonical
mv saw.toml.canonical.sig /etc/sawbones/saw.toml.sig
```

The signature is detached, in the namespace `sawbones-config`, over exactly the bytes `config canonical` prints. Raise `config_serial` with every signed change: a lower or equal serial over a changed text is not accepted. The trust anchor is the allowed-signers file named by `sawd daemon --config-allowed-signers` (default `/etc/sawbones/config_allowed_signers`). An unsigned or badly signed file still starts `sawd`, read-only, and `orient` says why.

## 10. Hot swap and versioning

`sawd reload --state-dir DIR`, run as the daemon's user, asks the running daemon to load the newly signed file. It checks in order and a refusal changes nothing: the principals are the running ones; `config_serial` is strictly above the running one; the plan; the owner's signature. A reload applies **only** added, removed and driver-swapped instruments. Any other change (pairs, nodes, limits, time source, an instrument's settings beyond its driver) is refused with "this needs a restart of sawd".

A **swap** is the same instrument id and driver name with a new version, hashes or paths. The new process is started and opened, its identity must match the pinned one, then the old one is retired; two processes never share a link. If the new one fails, the old one keeps the instrument and the report says why.

A **widening** is a new version that asks for more than the old manifest: new write frames, changed write frames, new command lines, new sysfs attributes, new link kinds, or a different safety table (`widen.rs`). The reload report prints `WIDENING for <id>: the new driver asks for more than the one before (...)` with phrases such as "new sysfs attribute(s)" or "new link kind(s): ...", and the journal records it, so the owner sees it when signing, not just a new hash. Because a third-party reader has no writes, its widenings are new `sysfs` attributes or a new link kind.

Version your driver per `[0-9a-z.+-]{1,32}`; any change to the executable changes its hash, so the configuration must change too. Bump `config_serial` for each swap.

## 11. Common refusals

| What you see | What it means |
| --- | --- |
| `kind <x> is not built in; a family of a third-party driver needs the driver_* keys` | A free `kind` without all six `driver_*` keys. |
| `a driver needs all of driver, driver_version, driver_exe, driver_exe_sha256, driver_manifest and driver_manifest_sha256` | Some but not all six keys. |
| `driver is [a-z0-9_.] and driver_version [0-9a-z.+-], 1 to 32 bytes` | A name or version breaks the patterns. |
| `driver hashes are 64 lowercase hex digits (SHA-256)` | A hash is not lowercase 64 hex. |
| the executable's or the manifest's SHA-256 is not the admitted one | A file changed after you hashed it, or the wrong path. Rehash, change the entry, raise `config_serial`. |
| the manifest's driver name or version is not the admitted one | The manifest file does not match the `driver` and `driver_version` in the entry. |
| the manifest is not valid | A manifest rule of section 3 broke: unknown field, bad name, an over-long text, a capability that names an undeclared channel. The message names the rule. |
| `a third-party family may only listen on a serial port (serial_listen) until owner port marks cover it` | The manifest declares a `serial` link. |
| `driver not admitted: safety table <x> is for a Serial link, which the manifest does not declare` | `safety` names a table for a serial link. A manifest that does declare a `serial` link is refused earlier, because a third-party family may only listen. |
| `the driver declares a serial link and the instrument has no 'port'` | A `serial_listen` link and no `port` key. |
| `the instrument has a 'port' and the driver declares no serial link` | A `port` that nothing uses; likewise for `sysfs`. |
| `the 'sysfs' directory must be under /sys/` | A `sysfs` outside `/sys/`. |
| `the driver declares a command link and its manifest names no command safety table` | A `command` link without `bluez_gatt` or `passive_net`. |
| `driver not admitted: safety table <x> is for a ... link, which the manifest does not declare` | `safety` names a table for a link kind the manifest lacks. |
| `instruments <a> and <b> name the same serial port` | One port is one instrument. |
| `'line' goes with 'port'`, or `'line' must look like 115200-8N1` | A bad `line`. |
| `refused: the configuration's config_serial is N, not above the running M` | A reload with a serial not above the running one. |
| `refused: ...; this needs a restart of sawd` | A reload that changes more than instruments' drivers. |
| The instrument is withheld | Missed deadlines, malformed frames, an identity that changed after restart, a refused link call (three withhold it), or, for a `listen_quiet` driver, silence or noise from the device. `inventory` gives the reason. |

## Logging and telemetry

What a driver writes to stderr, and the log frames it sends, now reach the system journal, tagged with the instrument and the driver. They are rate-limited, cut to printable ASCII, and each line is at most 160 bytes. The journal is read by operators and kept, so a driver must never print secrets, keys, tokens or raw recordings, not even in an error message. Print what went wrong and where, not what the device or the user said.

`sawd diag` shows the last 20 of these lines, along with the daemon's state.

Every `ev=` event name the tools emit is on a closed list: [`telemetry-events.md`](telemetry-events.md). A CI check keeps the list and the code in step.

## 12. Checklist

1. Manifest valid under `Manifest::parse`, with every observation of your sim input accepted by `ChannelDecl::accepts`.
2. Only `serial_listen`, `sysfs` or `none`; no writes, no commands, no `safety`.
3. `describe` returns the exact manifest bytes; `--print-manifest` prints the same.
4. Stage 2 sandbox installed (the SDK does it).
5. Silent and noisy lines are quiet polls and `health` counters, not errors.
6. A static executable for the brain's machine, and `saw-driver-conformance` passes in your CI.
7. Install in the documented layout, hash the installed files, add the six `driver_*` keys and the endpoint key, raise `config_serial`, and have the owner sign.
8. Tests and a sim mode run in CI, not locally.
