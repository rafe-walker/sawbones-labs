//! `sawd`: the S.A.W. MVP host.
//!
//! ```text
//! sawd daemon --config FILE --state-dir DIR --unit-id ID [--config-allowed-signers PATH]
//!                                                  the S.A.W. host (the service)
//! sawd front [--socket PATH]                  what the MCP client runs: a relay to the daemon
//! sawd config canonical FILE                  print the canonical text the owner signs
//! sawd config diff FILE --state-dir DIR       what changed since the last signed configuration
//! sawd reload --state-dir DIR                 apply a newly signed configuration without a restart
//! sawd diag --state-dir DIR                   a read-only plain-text dump from the running daemon
//!
//! single-process development mode (not for the brain):
//! sawd --sim                         the simulated unit, MCP on stdio
//! sawd --config FILE [--state-dir DIR]   real instruments, MCP on stdio
//! sawd --config FILE [--state-dir DIR] --headless   poll only, no MCP
//! ```
//!
//! Nothing but MCP messages is written on stdout; errors go to stderr. In
//! live mode a thread reads stdin, so the poll loop runs between messages.
//!
//! The daemon is the only process that opens an instrument or the state
//! directory; the front end is started per connection and relays bytes to the
//! daemon's socket, trusted for nothing (see `sawbones_mvp_host::daemon`). The
//! single-process modes run everything as whoever started them, with no
//! principal and one latch for the process: they are for development on the
//! simulated unit and for the fake unit tests, not for the brain.

use std::io::{self, BufReader, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use sawbones_instrument::{Clock, SystemClock};
use sawbones_mcp::{read_message, serve, too_long_reply, Server};
use sawbones_mvp_host::config;
use sawbones_mvp_host::outbox::{OutboxSink, StatedClock};
use sawbones_mvp_host::readers::real_opener_in;
use sawbones_mvp_host::sawdlog;
use sawbones_mvp_host::sim::SimWorld;
use sawbones_mvp_host::{Bench, Host};
use sawbones_telemetry::Level;

const USAGE: &str = "usage: sawd daemon --config FILE --state-dir DIR [--unit-id ID] [--config-allowed-signers PATH]\n       sawd front [--socket PATH]\n       sawd config canonical FILE\n       sawd config diff FILE --state-dir DIR\n       sawd reload --state-dir DIR\n       sawd diag --state-dir DIR\n       sawd --sim | sawd --config FILE [--state-dir DIR] [--headless]   (single-process development mode, not for the brain)\n       sawd --help";

/// Printed by `--help`.
const HELP: &str = "sawd: the S.A.W. MVP host\n\nOn the brain:\n  sawd daemon --config FILE --state-dir DIR [--unit-id ID] [--config-allowed-signers PATH]\n      The S.A.W. host, run by the service user. It alone opens the instruments and the\n      state directory, opens each port once at start, and serves MCP on the Unix\n      socket named in the configuration (default /run/sawbones/sawd.sock). It\n      takes each caller from the socket's peer credentials and keeps one taint latch\n      per principal. The owner's signature on the configuration counts only with\n      --unit-id equal to the file's unit_id, and an allowed-signers file (default\n      /etc/sawbones/config_allowed_signers) that root or the daemon's user owns, in\n      directories only they can write.\n  sawd front [--socket PATH]\n      What the MCP client runs (over ssh): connects to the daemon's socket and\n      relays bytes. Opens no device or state file and is trusted for nothing.\n  sawd config canonical FILE\n      Prints the canonical text of the parsed configuration: the text the owner signs\n      (ssh-keygen -Y sign -n sawbones-config). Comments, spacing and order do not change it.\n  sawd config diff FILE --state-dir DIR\n      Prints the lines that differ from the canonical text the daemon last accepted as\n      signed (config.signed in the state directory): '- ' removed, '+ ' added.\n  sawd reload --state-dir DIR\n      Run as the daemon's user: asks the running daemon to reload its configuration file\n      without a restart. It applies only a newly signed file (same signature checks as at\n      start, config_serial above the running one) that adds, removes or version-swaps\n      instrument drivers; anything else is refused with a restart-needed reason.\n  sawd diag --state-dir DIR\n      Run as the daemon's user: asks the running daemon for a plain-text dump on standard\n      output: version, uptime, configuration serial and signature, journal and store state,\n      and for each instrument its state, last error (sanitised), driver pid, counters and the\n      last 20 driver stderr lines. It changes nothing and holds no keys or reading values.\n\n\nSingle-process development mode (not for the brain: no principals, no separation,\nruns everything as whoever started it):\n  sawd --sim\n  sawd --config FILE [--state-dir DIR] [--headless]\n";

/// The longest the loop sleeps between instrument polls.
const MAX_WAIT: Duration = Duration::from_millis(1000);

#[derive(Debug, Default)]
struct Args {
    sim: bool,
    config: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    headless: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args::default();
    let mut it = std::env::args_os().skip(1);
    while let Some(arg) = it.next() {
        match arg.to_str() {
            Some("--sim") => a.sim = true,
            Some("--headless") => a.headless = true,
            Some("--config") => a.config = Some(it.next().ok_or(USAGE)?.into()),
            Some("--state-dir") => a.state_dir = Some(it.next().ok_or(USAGE)?.into()),
            _ => return Err(USAGE.to_owned()),
        }
    }
    match (a.sim, &a.config) {
        (true, None) if !a.headless && a.state_dir.is_none() => Ok(a),
        (false, Some(_)) => Ok(a),
        _ => Err(USAGE.to_owned()),
    }
}

fn usage_exit() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(2)
}

fn fail(message: &str) -> ! {
    sawdlog::log(Level::Error, "fatal", message);
    std::process::exit(1)
}

/// Exit status for "the configuration cannot be loaded" (`EX_CONFIG`, from
/// `sysexits.h`). The unit names it in `RestartPreventExitStatus=`, so a
/// configuration that can never load stops the service with its reason in the
/// journal instead of restarting it every five seconds for ever (#344).
const EXIT_CONFIG: i32 = 78;

fn fail_config(message: &str) -> ! {
    sawdlog::log(Level::Error, "config.invalid", message);
    std::process::exit(EXIT_CONFIG)
}

fn main() {
    let mut argv = std::env::args_os().skip(1);
    match argv.next().as_deref().and_then(|a| a.to_str()) {
        Some("daemon") => daemon_main(argv.collect()),
        Some("front") => front_main(argv.collect()),
        Some("config") => config_main(argv.collect()),
        Some("reload") => reload_main(argv.collect()),
        Some("diag") => diag_main(argv.collect()),
        Some("--help" | "-h") => {
            print!("{HELP}");
            return;
        }
        _ => {}
    }
    let args = parse_args().unwrap_or_else(|usage| {
        eprintln!("{usage}");
        std::process::exit(2)
    });
    if args.sim {
        let world = SimWorld::new().unwrap_or_else(|e| fail(&format!("sim tree: {}", e.kind())));
        let bench = Bench::sim(world).unwrap_or_else(|e| fail(&e.to_string()));
        let mut server = Server::with_backend(bench);
        let stdin = io::stdin();
        let stdout = io::stdout();
        if let Err(e) = serve(&mut server, BufReader::new(stdin.lock()), stdout.lock()) {
            fail(&e.kind().to_string());
        }
        return;
    }
    let path = args.config.unwrap_or_else(|| fail(USAGE));
    let config = config::load(&path).unwrap_or_else(|e| fail(&e.to_string()));
    if let Some(dir) = &args.state_dir {
        if !dir.is_dir() {
            fail("--state-dir is not a directory");
        }
    }
    if args.state_dir.is_none()
        && config
            .instruments
            .iter()
            .any(|i| i.kind == config::Kind::SerialTap)
    {
        fail("a serial_tap instrument needs --state-dir: its capture files go there");
    }
    // Development mode with a state directory is held to the daemon's two
    // rules: private files, and one process per state directory.
    sawbones_mvp_host::daemon::set_private_umask();
    let _state_lock = args.state_dir.as_deref().map(|dir| {
        sawbones_mvp_host::daemon::take_state_lock(dir).unwrap_or_else(|e| fail(&e.to_string()))
    });
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    // A mark or power date later than the unit clock's date is refused
    // before any port is opened (#498).
    config
        .check_dates_at(clock.now().as_unix_nanos())
        .unwrap_or_else(|e| fail(&e.to_string()));
    let stated = StatedClock::new(Arc::clone(&clock), config.time_source);
    let heartbeat = Duration::from_secs(config.heartbeat_s);
    let mut host = Host::new(config, Arc::clone(&clock), |c| {
        real_opener_in(c, Arc::clone(&clock), args.state_dir.clone())
    });
    // The export outbox, in the state directory. If it cannot open, the
    // S.A.W. still serves readings and orient says the outbox is off.
    if let Some(dir) = &args.state_dir {
        match OutboxSink::open(dir, stated, heartbeat) {
            Ok(sink) => host.set_sink(Box::new(sink)),
            Err(e) => sawdlog::log(
                Level::Warn,
                "outbox.unavailable",
                &format!("{e}; serving without the outbox"),
            ),
        }
    }
    if args.headless {
        loop {
            host.tick();
            std::thread::sleep(wait(&host));
        }
    }
    live(Server::with_backend(Bench::live(host)));
}

/// How long until the next instrument is due, at most [`MAX_WAIT`].
fn wait(host: &Host) -> Duration {
    let Some(due) = host.next_due() else {
        return MAX_WAIT;
    };
    let ns = due.nanos_since(host.now()).max(0);
    Duration::from_nanos(u64::try_from(ns).unwrap_or(0)).min(MAX_WAIT)
}

/// Serves MCP on stdio while ticking the host between messages.
fn live(mut server: Server<Bench>) {
    let (tx, rx) = mpsc::channel::<Option<Vec<u8>>>();
    std::thread::spawn(move || {
        let stdin = io::stdin();
        let mut input = BufReader::new(stdin.lock());
        let mut buf = Vec::new();
        loop {
            match read_message(&mut input, &mut buf) {
                Ok(Some(false)) => {
                    if tx.send(Some(buf.clone())).is_err() {
                        return;
                    }
                }
                Ok(Some(true)) => {
                    if tx.send(None).is_err() {
                        return;
                    }
                }
                Ok(None) | Err(_) => return,
            }
        }
    });
    let stdout = io::stdout();
    let mut out = stdout.lock();
    loop {
        server.backend_mut().host_mut().tick();
        server.backend_mut().observe();
        let timeout = wait(server.backend().host());
        let message = match rx.recv_timeout(timeout) {
            Ok(m) => m,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        };
        let reply = match message {
            Some(line) => {
                // Progress notifications go out before the reply.
                let mut cut = false;
                let reply = server.handle_with(&line, &mut |note| {
                    cut = cut
                        || out
                            .write_all(note.as_bytes())
                            .and_then(|()| out.write_all(b"\n"))
                            .and_then(|()| out.flush())
                            .is_err();
                });
                if cut {
                    return;
                }
                reply
            }
            None => Some(too_long_reply()),
        };
        if let Some(reply) = reply {
            let written = out
                .write_all(reply.as_bytes())
                .and_then(|()| out.write_all(b"\n"))
                .and_then(|()| out.flush());
            if written.is_err() {
                return;
            }
        }
    }
}

/// `sawd reload --state-dir DIR`: asks the running daemon to reload its
/// signed configuration (attach, detach, driver swap) and prints its answer.
/// Exits 0 if it was applied, 1 if refused or unanswered.
fn reload_main(args: Vec<std::ffi::OsString>) -> ! {
    let mut it = args.into_iter();
    let dir = match (it.next(), it.next(), it.next()) {
        (Some(flag), Some(dir), None) if flag.to_str() == Some("--state-dir") => PathBuf::from(dir),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2)
        }
    };
    match sawbones_mvp_host::daemon::request_reload(&dir, Duration::from_secs(60)) {
        Ok((applied, lines)) => {
            for l in lines {
                println!("{l}");
            }
            std::process::exit(i32::from(!applied))
        }
        Err(why) => {
            eprintln!("sawd reload: {why}");
            std::process::exit(1)
        }
    }
}

/// `sawd diag --state-dir DIR`: asks the running daemon for its plain-text
/// state dump and prints it. Changes nothing. Exits 0 once printed, 1 if
/// unanswered.
fn diag_main(args: Vec<std::ffi::OsString>) -> ! {
    let mut it = args.into_iter();
    let dir = match (it.next(), it.next(), it.next()) {
        (Some(flag), Some(dir), None) if flag.to_str() == Some("--state-dir") => PathBuf::from(dir),
        _ => usage_exit(),
    };
    match sawbones_mvp_host::daemon::request_diag(&dir, Duration::from_secs(10)) {
        Ok(text) => {
            let mut out = io::stdout().lock();
            if out
                .write_all(text.as_bytes())
                .and_then(|()| out.flush())
                .is_err()
            {
                fail("cannot write to standard output");
            }
            std::process::exit(0)
        }
        Err(why) => {
            eprintln!("sawd diag: {why}");
            std::process::exit(1)
        }
    }
}

/// `sawd front [--socket PATH]`.
fn front_main(args: Vec<std::ffi::OsString>) -> ! {
    let mut socket = PathBuf::from(sawbones_mvp_host::daemon_config::DEFAULT_SOCKET);
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.to_str() {
            Some("--socket") => match it.next() {
                Some(p) => socket = p.into(),
                None => {
                    eprintln!("{USAGE}");
                    std::process::exit(2)
                }
            },
            _ => {
                eprintln!("{USAGE}");
                std::process::exit(2)
            }
        }
    }
    std::process::exit(sawbones_mvp_host::front::run(&socket))
}

/// `sawd config canonical FILE` and
/// `sawd config diff FILE --state-dir DIR`.
fn config_main(args: Vec<std::ffi::OsString>) -> ! {
    use sawbones_mvp_host::{canonical, config_sig};
    let mut it = args.into_iter();
    let sub = it.next();
    let Some(file) = it.next().map(PathBuf::from) else {
        usage_exit()
    };
    let mut state_dir: Option<PathBuf> = None;
    while let Some(arg) = it.next() {
        match (arg.to_str(), sub.as_deref().and_then(|s| s.to_str())) {
            (Some("--state-dir"), Some("diff")) => match it.next() {
                Some(v) => state_dir = Some(v.into()),
                None => usage_exit(),
            },
            _ => usage_exit(),
        }
    }
    let loaded = config::load(&file).unwrap_or_else(|e| fail(&e.to_string()));
    // A file for the daemon (it has principals) is signed with its
    // principals in the text, exactly as the daemon builds it (#496); a file
    // for the single-process modes has none.
    // A broken `[daemon]` table is an error, not a text without principals
    // that the daemon would never build (#510); a file with no `[daemon]`
    // table at all gives none.
    let principals = sawbones_mvp_host::daemon_config::principals_for_signing(&file)
        .unwrap_or_else(|e| fail(&e.to_string()));
    let text = canonical::canonical_with(&loaded, &principals);
    match (sub.as_deref().and_then(|s| s.to_str()), state_dir) {
        (Some("canonical"), None) => {
            // Exactly the bytes that are signed: no extra newline.
            let mut out = io::stdout().lock();
            if out
                .write_all(text.as_bytes())
                .and_then(|()| out.flush())
                .is_err()
            {
                fail("cannot write to standard output");
            }
            std::process::exit(0)
        }
        (Some("diff"), Some(dir)) => {
            match config_sig::last_signed(&dir) {
                None => {
                    println!(
                        "no configuration has been accepted as signed yet (no {} in the state directory); every line is new:",
                        config_sig::SIGNED_FILE
                    );
                    print!("{}", canonical::diff("", &text));
                }
                Some(old) => {
                    let d = canonical::diff(&old, &text);
                    if d.is_empty() {
                        println!("no difference from the last configuration accepted as signed");
                    } else {
                        println!("difference from the last configuration accepted as signed ('- ' removed, '+ ' added):");
                        print!("{d}");
                    }
                }
            }
            std::process::exit(0)
        }
        _ => usage_exit(),
    }
}

/// `sawd daemon --config FILE --state-dir DIR`.
fn daemon_main(args: Vec<std::ffi::OsString>) -> ! {
    let mut config_path: Option<PathBuf> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut allow_own_uid = false;
    let mut unit_id: Option<String> = None;
    let mut allowed_signers = PathBuf::from(sawbones_mvp_host::daemon::DEFAULT_ALLOWED_SIGNERS);
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        // The switch exists only in debug builds (tests and development): a
        // release `sawd`, the one that is installed, has no such flag
        // and rejects it as unknown like any other argument.
        #[cfg(debug_assertions)]
        if arg.to_str() == Some("--allow-own-uid") {
            allow_own_uid = true;
            continue;
        }
        match (arg.to_str(), it.next()) {
            (Some("--config"), Some(v)) => config_path = Some(v.into()),
            (Some("--state-dir"), Some(v)) => state_dir = Some(v.into()),
            (Some("--config-allowed-signers"), Some(v)) => allowed_signers = v.into(),
            (Some("--unit-id"), Some(v)) => {
                unit_id = Some(v.into_string().unwrap_or_else(|_| usage_exit()));
            }
            _ => {
                eprintln!("{USAGE}");
                std::process::exit(2)
            }
        }
    }
    #[cfg(debug_assertions)]
    if allow_own_uid {
        sawdlog::log(
            Level::Warn,
            "dev.own_uid",
            "--allow-own-uid: development mode, the daemon's own user may be a principal",
        );
    }
    #[cfg(not(debug_assertions))]
    let _ = &mut allow_own_uid;
    let (Some(config_path), Some(state_dir)) = (config_path, state_dir) else {
        eprintln!("{USAGE}");
        std::process::exit(2)
    };
    let (config, daemon_config) = sawbones_mvp_host::daemon_config::load(&config_path)
        .unwrap_or_else(|e| fail_config(&e.to_string()));
    let settings = sawbones_mvp_host::daemon::Settings {
        config: daemon_config,
        state_dir: state_dir.clone(),
        tuning: sawbones_mvp_host::daemon::Tuning::default(),
        config_path: Some(config_path.clone()),
        allowed_signers: Some(allowed_signers),
        unit_id,
        allow_own_uid,
    };
    // The host is built on the daemon's unit thread: it is not `Send`.
    let dir = state_dir;
    let make = move || sawbones_mvp_host::daemon::real_host(config, &dir);
    let daemon = sawbones_mvp_host::daemon::Daemon::start(settings, make)
        .unwrap_or_else(|e| fail(&e.to_string()));
    sawdlog::log(Level::Info, "daemon.listening", "daemon listening");
    match daemon.serve() {
        Ok(()) => std::process::exit(0),
        Err(e) => fail(&e.to_string()),
    }
}
