//! Hot attach, detach and driver version swap on a running `sawd` (#534,
//! step 3; `docs/driver-contract.md`, sections 5 and 6).
//!
//! Each test starts the daemon in this process (the code `sawd daemon` runs),
//! with a test attacher that starts the sim driver as a plain child behind
//! `saw-driver-launch`, and talks to it over its socket as an MCP client. The
//! configuration is signed with a throwaway key, and every change goes through
//! the daemon's own reload (`sawd reload`'s request file, or the stopper), so
//! the signature, the serial and the "only instruments change" rules are the
//! real ones. The tests live in this package because cargo gives a test the
//! binaries of its own package only. Every id and value is synthetic.
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use sawbones_driver_host::simkit::{manifest_version, manifest_widened, SIM_NAME};
use sawbones_driver_host::{
    sha256_hex, Admission, AdmittedDriver, Limits, LinkSet, RemoteConfig, RemoteInstrument,
    SpawnSpec, StaticWriteCheck, SwapTo,
};
use sawbones_instrument::{InstrumentError, InstrumentKind};
use sawbones_mvp_host::config::InstrumentConfig;
use sawbones_mvp_host::daemon::{
    real_host, request_reload, Daemon, DaemonError, Settings, Stopper, Tuning,
};
use sawbones_mvp_host::daemon_config;
use sawbones_mvp_host::host::{Attacher, Driver, Opener};
use sawbones_mvp_host::peer::{check_dir_chain, current_uid};

const SIM: &str = env!("CARGO_BIN_EXE_saw-driver-sim");
const LAUNCHER: &str = env!("CARGO_BIN_EXE_saw-driver-launch");
const KEYGEN: &str = "/usr/bin/ssh-keygen";
const BOUND: Duration = Duration::from_secs(30);
const BENCH: &str = "bench-1";

static NEXT: AtomicU64 = AtomicU64::new(0);

// ---- the test attacher ------------------------------------------------------

/// What the sim driver is started as, by the version the configuration names:
/// `0.1.0` and `0.2.0` are the same driver at two versions, `0.3.0` asks for
/// one more write frame (a widening), `0.9.0` is a build whose manifest is not the admitted one (a swap to it must fail and leave the old version serving).
fn spawn_args(version: &str) -> Vec<String> {
    let mut a = vec!["--version".to_owned(), version.to_owned()];
    match version {
        "0.3.0" => a.push("--widen".to_owned()),
        "0.9.0" => {
            a.push("--mode".to_owned());
            a.push("wrong_manifest".to_owned());
        }
        _ => {}
    }
    a
}

fn manifest_of(version: &str) -> String {
    if version == "0.3.0" {
        manifest_widened(version)
    } else {
        manifest_version(version)
    }
}

fn limits() -> Limits {
    Limits {
        startup_deadline: Duration::from_secs(10),
        request_deadline: Duration::from_secs(3),
        close_deadline: Duration::from_millis(500),
        restart_floor: Duration::from_millis(100),
        restart_cap: Duration::from_millis(400),
        ..Limits::default()
    }
}

/// Admits the driver the instrument's entry names, as `saw-driver-sim`
/// started directly (no root spawner in CI).
fn admit(work: &Path, c: &InstrumentConfig) -> Result<SwapTo, String> {
    let e = c
        .driver
        .as_ref()
        .ok_or_else(|| "the instrument names no driver".to_owned())?;
    let driver = AdmittedDriver::load(&Admission {
        name: e.name.clone(),
        version: e.version.clone(),
        exe_path: e.exe.clone(),
        exe_sha256: e.exe_sha256.clone(),
        manifest_path: e.manifest.clone(),
        manifest_sha256: e.manifest_sha256.clone(),
    })
    .map_err(|e| format!("driver not admitted: {e}"))?;
    Ok(SwapTo {
        driver: std::sync::Arc::new(driver),
        spawn: SpawnSpec {
            launcher: PathBuf::from(LAUNCHER),
            work_dir: work.to_path_buf(),
            args: spawn_args(&e.version),
            spawner_socket: None,
        },
        write_check: Box::new(StaticWriteCheck::new()),
    })
}

struct SimAttacher {
    work: PathBuf,
}

impl Attacher for SimAttacher {
    fn opener(&mut self, config: &InstrumentConfig) -> Opener {
        let (work, config) = (self.work.clone(), config.clone());
        Box::new(move || {
            let to = admit(&work, &config).map_err(InstrumentError::Io)?;
            let mut remote = RemoteConfig::new(
                config.id.clone(),
                InstrumentKind::Multimeter,
                to.driver,
                to.spawn,
                LinkSet::new(),
            );
            remote.limits = limits();
            remote.write_check = to.write_check;
            Ok(Driver::Configurable(Box::new(RemoteInstrument::new(
                remote,
            )?)))
        })
    }

    fn admit(&mut self, config: &InstrumentConfig) -> Result<SwapTo, String> {
        admit(&self.work, config)
    }
}

// ---- the world --------------------------------------------------------------

/// A private directory whose every parent passes the daemon's own check.
fn new_dir() -> PathBuf {
    let me = current_uid();
    let n = NEXT.fetch_add(1, Ordering::SeqCst);
    for base in [
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/hot-attach-tests"),
    ] {
        std::fs::create_dir_all(&base).unwrap();
        let Ok(real) = std::fs::canonicalize(&base) else {
            continue;
        };
        if check_dir_chain(&real, me).is_ok() {
            let dir = real.join(format!("h{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir(&dir).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            return dir;
        }
    }
    panic!("no directory the daemon accepts for the tests");
}

/// Whether `ssh-keygen` is installed; under CI a missing one fails the test.
fn have_keygen() -> bool {
    if Path::new(KEYGEN).is_file() {
        return true;
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "CI is set and {KEYGEN} is not installed"
    );
    eprintln!("skipped: {KEYGEN} is not installed");
    false
}

/// One instrument of a configuration: its id and the sim driver's version.
type Inst = (&'static str, &'static str);

struct World {
    dir: PathBuf,
    sock: PathBuf,
    state: PathBuf,
    config: PathBuf,
    key: PathBuf,
    allowed: PathBuf,
    daemon: Option<(Stopper, JoinHandle<Result<(), DaemonError>>)>,
}

impl World {
    /// A world with a throwaway owner key, an allowed-signers file, and a
    /// daemon running the configuration with no instrument at serial 1.
    fn start(tag: &str) -> Option<World> {
        if !have_keygen() {
            return None;
        }
        let dir = new_dir();
        std::fs::write(dir.join("test-name"), tag).unwrap();
        let run = dir.join("run");
        let state = dir.join("state");
        let work = dir.join("work");
        for d in [&run, &state, &work] {
            std::fs::create_dir(d).unwrap();
        }
        std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o711)).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o755)).unwrap();
        let key = dir.join("owner-key");
        assert!(Command::new(KEYGEN)
            .args(["-q", "-t", "ed25519", "-N", "", "-C", "", "-f"])
            .arg(&key)
            .status()
            .unwrap()
            .success());
        let public = std::fs::read_to_string(key.with_extension("pub")).unwrap();
        let mut words = public.split_whitespace();
        let line = format!("{} {}", words.next().unwrap(), words.next().unwrap());
        let allowed = dir.join("allowed_signers");
        std::fs::write(
            &allowed,
            format!("owner namespaces=\"sawbones-config\" {line}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&allowed, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut w = World {
            sock: run.join("sawd.sock"),
            config: dir.join("saw.toml"),
            dir,
            state,
            key,
            allowed,
            daemon: None,
        };
        w.sign(1, &[]);
        let (config, daemon_cfg) = daemon_config::load(&w.config).expect("configuration");
        let (state, work) = (w.state.clone(), w.dir.join("work"));
        let daemon = Daemon::start(
            Settings {
                config: daemon_cfg,
                state_dir: w.state.clone(),
                tuning: Tuning {
                    read_poll: Duration::from_millis(100),
                    write_timeout: Duration::from_millis(800),
                    partial_line_limit: Duration::from_millis(1500),
                    min_gap: Duration::from_millis(1),
                    state_sweep: Duration::from_millis(300),
                },
                config_path: Some(w.config.clone()),
                allowed_signers: Some(w.allowed.clone()),
                unit_id: Some(BENCH.to_owned()),
                allow_own_uid: true,
            },
            move || {
                let mut host = real_host(config, &state)?;
                host.set_attacher(Box::new(SimAttacher { work }));
                Ok(host)
            },
        )
        .expect("the daemon starts");
        let stopper = daemon.stopper();
        let join = std::thread::spawn(move || daemon.serve());
        w.daemon = Some((stopper, join));
        Some(w)
    }

    /// The configuration text at `serial` with `instruments`, written with
    /// its signature. The driver files are made as the text needs them.
    fn sign(&self, serial: u64, instruments: &[Inst]) {
        let text = self.text(serial, instruments);
        self.put(&text, true);
    }

    fn text(&self, serial: u64, instruments: &[Inst]) -> String {
        let mut t = format!(
            "unit_id = \"{BENCH}\"\nconfig_serial = {serial}\n[host]\npoll_ms = 200\nhistory = 16\nmax_volts = \"12\"\ntime_source = \"real_time_clock\"\nheartbeat_s = 2\n"
        );
        let exe_hash = sha256_hex(&std::fs::read(SIM).unwrap());
        for (id, version) in instruments {
            let manifest = self.dir.join(format!("manifest-{version}.json"));
            let body = manifest_of(version);
            std::fs::write(&manifest, &body).unwrap();
            t.push_str(&format!(
                "\n[[instrument]]\nid = \"{id}\"\nkind = \"xdm1241\"\nport = \"/dev/null\"\nmark_set = \"2026-01-01\"\ndriver = \"{SIM_NAME}\"\ndriver_version = \"{version}\"\ndriver_exe = \"{SIM}\"\ndriver_exe_sha256 = \"{exe_hash}\"\ndriver_manifest = \"{}\"\ndriver_manifest_sha256 = \"{}\"\n",
                manifest.display(),
                sha256_hex(body.as_bytes()),
            ));
        }
        t.push_str(&format!(
            "\n[daemon]\nsocket = \"{}\"\n\n[[principal]]\nname = \"mac-1\"\nuid = {}\n",
            self.sock.display(),
            current_uid()
        ));
        t
    }

    /// Writes `text` as the configuration, and its signature when `sign`.
    fn put(&self, text: &str, sign: bool) {
        std::fs::write(&self.config, text).unwrap();
        let sig_path = PathBuf::from(format!("{}.sig", self.config.display()));
        if !sign {
            let _ = std::fs::remove_file(&sig_path);
            return;
        }
        let config = sawbones_mvp_host::config::parse(text).unwrap();
        let daemon = daemon_config::parse(text).unwrap();
        let canonical =
            sawbones_mvp_host::canonical::canonical_with(&config, &daemon.principal_entries());
        let file = self.dir.join("to-sign");
        std::fs::write(&file, canonical).unwrap();
        let _ = std::fs::remove_file(self.dir.join("to-sign.sig"));
        assert!(Command::new(KEYGEN)
            .args(["-Y", "sign", "-n", "sawbones-config", "-f"])
            .arg(&self.key)
            .arg(&file)
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success());
        std::fs::rename(self.dir.join("to-sign.sig"), sig_path).unwrap();
    }

    /// Signs and asks the daemon to reload, as `sawd reload` does. Returns
    /// whether it was applied, and the report lines.
    fn reload_to(&self, serial: u64, instruments: &[Inst]) -> (bool, Vec<String>) {
        self.sign(serial, instruments);
        self.reload()
    }

    fn reload(&self) -> (bool, Vec<String>) {
        request_reload(&self.state, BOUND).expect("the daemon answers a reload request")
    }

    fn client(&self) -> Client {
        let mut c = Client::connect(&self.sock);
        c.init();
        c
    }

    /// The text of the journal file of the daemon.
    fn journal(&self) -> String {
        std::fs::read_to_string(
            self.state
                .join(sawbones_mvp_host::journal::JOURNAL_DIR)
                .join(sawbones_mvp_host::journal::JOURNAL_FILE),
        )
        .unwrap_or_default()
    }

    fn journal_lines(&self, event: &str) -> Vec<String> {
        let want = format!("\"event\":\"{event}\"");
        self.journal()
            .lines()
            .filter(|l| l.contains("\"kind\":\"driver\"") && l.contains(&want))
            .map(str::to_owned)
            .collect()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        if let Some((stopper, join)) = self.daemon.take() {
            stopper.stop();
            let _ = join.join();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ---- an MCP client on the daemon's socket ----------------------------------

struct Client {
    out: UnixStream,
    lines: BufReader<UnixStream>,
    next: i64,
}

impl Client {
    fn connect(sock: &Path) -> Client {
        let out = UnixStream::connect(sock).expect("connect");
        out.set_read_timeout(Some(BOUND)).unwrap();
        out.set_write_timeout(Some(BOUND)).unwrap();
        let lines = BufReader::new(out.try_clone().unwrap());
        Client {
            out,
            lines,
            next: 1,
        }
    }

    fn send(&mut self, v: &Value) {
        let mut line = serde_json::to_string(v).unwrap();
        line.push('\n');
        self.out.write_all(line.as_bytes()).unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let mut line = String::new();
            let n = self.lines.read_line(&mut line).expect("a reply in time");
            assert!(n > 0, "the daemon closed the connection");
            let v: Value = serde_json::from_str(&line).expect("a JSON line");
            if v["id"] == id {
                return v;
            }
        }
    }

    fn init(&mut self) {
        self.request(
            "initialize",
            json!({ "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": { "name": "t", "version": "0" } }),
        );
        self.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    }

    /// The whole `tools/call` result object.
    fn call(&mut self, tool: &str, arguments: Value) -> Value {
        let r = self.request(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        );
        assert!(r["result"].is_object(), "{r}");
        r["result"].clone()
    }

    fn saw(&mut self, tool: &str, arguments: Value) -> Value {
        self.call(tool, arguments)["structuredContent"]["saw"].clone()
    }

    fn ping(&mut self) -> bool {
        self.request("ping", json!({}))["result"].is_object()
    }

    fn epoch(&mut self) -> u64 {
        self.saw("orient", json!({}))["inventory_epoch"]
            .as_u64()
            .expect("orient carries inventory_epoch")
    }

    /// The inventory row of `id`, if the inventory has one.
    fn row(&mut self, id: &str) -> Option<Value> {
        let inv = self.saw("inventory", json!({ "kind": "instruments" }));
        inv["instruments"]
            .as_array()?
            .iter()
            .find(|r| r["id"] == id)
            .cloned()
    }

    /// Waits until `id`'s row has `state`, and returns it.
    fn row_in_state(&mut self, id: &str, state: &str) -> Value {
        let until = Instant::now() + BOUND;
        loop {
            let row = self.row(id);
            if let Some(r) = row {
                if r["state"] == state {
                    return r;
                }
            }
            assert!(
                Instant::now() < until,
                "{id} never reached {state}: {:?}",
                self.row(id)
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// The newest value of `<id>/primary` through `read`.
    fn value_of(&mut self, id: &str) -> String {
        let r = self.call("read", json!({ "instrument": id }));
        assert_eq!(r["isError"], false, "{r}");
        r["content"][0]["text"].as_str().unwrap().to_owned()
    }
}

fn say(lines: &[String]) -> String {
    lines.join("\n")
}

fn driver_version(row: &Value) -> String {
    row["driver"]["version"].as_str().unwrap_or("").to_owned()
}

// ---- tests ------------------------------------------------------------------

#[test]
fn regression_534_attach_and_detach_the_sim_driver_on_a_running_sawd_keep_the_session() {
    let Some(w) = World::start("attach-detach") else {
        return;
    };
    let mut c = w.client();
    assert_eq!(c.epoch(), 1);
    assert!(c.row("sim1").is_none());

    // Attach: a newly signed configuration with one more instrument.
    let (applied, lines) = w.reload_to(2, &[("sim1", "0.1.0")]);
    assert!(applied, "{}", say(&lines));
    assert!(say(&lines).contains("attached sim1"), "{}", say(&lines));
    // The same connection sees it: the session was kept.
    assert!(c.ping());
    let row = c.row_in_state("sim1", "serving");
    assert_eq!(row["driver"]["name"], SIM_NAME);
    assert_eq!(driver_version(&row), "0.1.0");
    assert_eq!(c.epoch(), 2, "the inventory epoch went up by one");
    let first = c.value_of("sim1");
    assert!(first.contains("sim1"), "{first}");
    let journaled = w.journal_lines("attach");
    assert_eq!(journaled.len(), 1, "{}", w.journal());
    assert!(journaled[0].contains(SIM_NAME) && journaled[0].contains("0.1.0"));
    assert!(journaled[0].contains("exe_sha256"), "{}", journaled[0]);

    // Detach: the next signed configuration drops it.
    let (applied, lines) = w.reload_to(3, &[]);
    assert!(applied, "{}", say(&lines));
    assert!(say(&lines).contains("detached sim1"), "{}", say(&lines));
    assert!(c.ping(), "the session survived the detach");
    let row = c.row("sim1").expect("a detached instrument stays listed");
    assert_eq!(row["state"], "detached");
    assert_eq!(c.epoch(), 3);
    // Its last values stay visible in inventory, but a read is refused.
    let r = c.call("read", json!({ "instrument": "sim1" }));
    assert_eq!(r["isError"], true, "{r}");
    assert!(
        r["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("instrument_detached"),
        "{r}"
    );
    assert_eq!(
        r["structuredContent"]["saw"]["error"]["code"],
        "instrument_detached"
    );
    assert_eq!(w.journal_lines("detach").len(), 1, "{}", w.journal());

    // The same id can come back; it takes its place again.
    let (applied, lines) = w.reload_to(4, &[("sim1", "0.1.0")]);
    assert!(applied, "{}", say(&lines));
    c.row_in_state("sim1", "serving");
    assert_eq!(c.epoch(), 4);
    assert!(c.ping());
}

#[test]
fn regression_534_a_version_swap_keeps_the_instrument_serving_and_flags_a_widening() {
    let Some(w) = World::start("swap") else {
        return;
    };
    let mut c = w.client();
    let (applied, lines) = w.reload_to(2, &[("sim1", "0.1.0")]);
    assert!(applied, "{}", say(&lines));
    c.row_in_state("sim1", "serving");
    let epoch = c.epoch();

    // The same driver at a new version, with nothing more asked for.
    let (applied, lines) = w.reload_to(3, &[("sim1", "0.2.0")]);
    assert!(applied, "{}", say(&lines));
    assert!(
        say(&lines).contains("swapped sim1 to driver version 0.2.0"),
        "{}",
        say(&lines)
    );
    assert!(!say(&lines).contains("WIDENING"), "{}", say(&lines));
    let row = c.row_in_state("sim1", "serving");
    assert_eq!(driver_version(&row), "0.2.0");
    assert_eq!(c.epoch(), epoch + 1);
    c.value_of("sim1");
    assert_eq!(w.journal_lines("swap").len(), 1, "{}", w.journal());
    assert!(c.ping());

    // A version whose write list grew is flagged, in the report and the journal.
    let (applied, lines) = w.reload_to(4, &[("sim1", "0.3.0")]);
    assert!(applied, "{}", say(&lines));
    assert!(say(&lines).contains("WIDENING for sim1"), "{}", say(&lines));
    assert!(say(&lines).contains("opc"), "{}", say(&lines));
    let swaps = w.journal_lines("swap");
    assert_eq!(swaps.len(), 2, "{}", w.journal());
    assert!(swaps[1].contains("\"widened\":{"), "{}", swaps[1]);
    assert!(swaps[1].contains("0.3.0") && swaps[1].contains("0.2.0"));
    let row = c.row_in_state("sim1", "serving");
    assert_eq!(driver_version(&row), "0.3.0");
}

#[test]
fn regression_534_a_failed_swap_gives_the_link_back_to_the_old_driver_and_says_why() {
    let Some(w) = World::start("swap-fails") else {
        return;
    };
    let mut c = w.client();
    let (applied, lines) = w.reload_to(2, &[("sim1", "0.1.0")]);
    assert!(applied, "{}", say(&lines));
    c.row_in_state("sim1", "serving");
    let epoch = c.epoch();

    // 0.9.0 is a build whose manifest is not the admitted one.
    let (applied, lines) = w.reload_to(3, &[("sim1", "0.9.0")]);
    assert!(
        applied,
        "the rest of the reload is applied: {}",
        say(&lines)
    );
    assert!(
        say(&lines).contains("swap of sim1 FAILED"),
        "{}",
        say(&lines)
    );
    assert!(
        say(&lines).contains("start_failed") || say(&lines).contains("start"),
        "{}",
        say(&lines)
    );
    // The old version still serves, and says so.
    let row = c.row_in_state("sim1", "serving");
    assert_eq!(driver_version(&row), "0.1.0");
    assert_eq!(
        c.epoch(),
        epoch,
        "a swap that did not happen is not an epoch change"
    );
    let before = c.value_of("sim1");
    std::thread::sleep(Duration::from_millis(600));
    let after = c.value_of("sim1");
    assert_ne!(before, after, "the old driver is still polled");
    let failed = w.journal_lines("swap_failed");
    assert_eq!(failed.len(), 1, "{}", w.journal());
    assert!(failed[0].contains("start_failed"), "{}", failed[0]);
    assert!(w.journal_lines("swap").is_empty());

    // The failed target is not the running configuration: a later signed
    // configuration moves from 0.1.0, not from 0.9.0.
    let (applied, lines) = w.reload_to(4, &[("sim1", "0.2.0")]);
    assert!(applied, "{}", say(&lines));
    assert!(
        say(&lines).contains("swapped sim1 to driver version 0.2.0"),
        "{}",
        say(&lines)
    );
    assert!(c.ping());
}

#[test]
fn regression_534_a_replayed_older_or_unsigned_configuration_and_a_restart_change_are_refused() {
    let Some(w) = World::start("refusals") else {
        return;
    };
    let mut c = w.client();
    let (applied, lines) = w.reload_to(5, &[("sim1", "0.1.0")]);
    assert!(applied, "{}", say(&lines));
    c.row_in_state("sim1", "serving");
    let epoch = c.epoch();

    // An older signed configuration (it would re-admit what a later one
    // removed) and the same serial again.
    for serial in [2, 5] {
        let (applied, lines) = w.reload_to(serial, &[]);
        assert!(!applied, "serial {serial}: {}", say(&lines));
        assert!(say(&lines).contains("not above"), "{}", say(&lines));
    }
    // The signature is checked, not only the serial: a higher serial whose
    // text was not signed is refused.
    let signed = w.text(6, &[]);
    w.put(&signed, true);
    std::fs::write(&w.config, w.text(6, &[("sim2", "0.1.0")])).unwrap();
    let (applied, lines) = w.reload();
    assert!(!applied, "{}", say(&lines));
    assert!(say(&lines).contains("signature"), "{}", say(&lines));

    // A change that is not an instrument is a restart, said so.
    let changed = w
        .text(7, &[("sim1", "0.1.0")])
        .replace("poll_ms = 200", "poll_ms = 400");
    w.put(&changed, true);
    let (applied, lines) = w.reload();
    assert!(!applied, "{}", say(&lines));
    assert!(say(&lines).contains("restart"), "{}", say(&lines));

    // Nothing changed through all of it, and the session is intact.
    assert_eq!(c.epoch(), epoch);
    let row = c.row_in_state("sim1", "serving");
    assert_eq!(driver_version(&row), "0.1.0");
    assert!(c.ping());
    // The running serial did not move: serial 6 still applies.
    let (applied, lines) = w.reload_to(6, &[("sim1", "0.2.0")]);
    assert!(applied, "{}", say(&lines));
}

#[test]
fn regression_534_wait_for_returns_when_the_inventory_epoch_changes_and_the_stopper_reloads() {
    let Some(w) = World::start("wait-epoch") else {
        return;
    };
    let mut waiter = w.client();
    let mut other = w.client();
    assert_eq!(other.epoch(), 1);
    // A wait on the epoch the caller last saw, on its own connection.
    let wait = std::thread::spawn(move || {
        let started = Instant::now();
        let out = waiter.saw(
            "wait_for",
            json!({ "inventory_epoch_changed_from": 1, "timeout_s": 60 }),
        );
        (out, started.elapsed())
    });
    std::thread::sleep(Duration::from_millis(500));
    // Another connection's tool calls are served while it waits, and the
    // reload (here by the stopper, the path a test has) ends it.
    assert!(other.ping());
    w.sign(2, &[("sim1", "0.1.0")]);
    let stopper = w.daemon.as_ref().unwrap().0.clone();
    let lines = stopper.reload().expect("the reload applies");
    assert!(say(&lines).contains("attached sim1"), "{}", say(&lines));
    let (out, took) = wait.join().unwrap();
    assert_eq!(out["outcome"], "epoch_changed", "{out}");
    assert_eq!(out["inventory_epoch"], 2, "{out}");
    assert!(took < Duration::from_secs(30), "{took:?}");
    // A wait from the epoch it is already on times out.
    let out = other.saw(
        "wait_for",
        json!({ "inventory_epoch_changed_from": 2, "timeout_s": 1 }),
    );
    assert_eq!(out["outcome"], "timed_out", "{out}");
}
