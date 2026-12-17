//! `sawd daemon`: the one long-lived process that holds the S.A.W.
//!
//! **This is the trust boundary of the S.A.W. MCP.** The daemon is the only
//! process that opens an instrument or the state directory. At start it
//! opens every configured port ([`Daemon::start`] ticks the host once before
//! it listens), and no tool call opens one: calls are served by
//! [`crate::tools::Bench::call_tool_as`], which never ticks.
//!
//! **Known gap (R369-7, not built here):** the host's own tick, which the
//! daemon runs on its schedule, still reopens an instrument whose driver
//! dropped after a fault or a replug, and opens one that was absent at start
//! when it first appears. The design's "a replugged port stays closed until
//! the owner acts" is not built; no caller can cause an open, but the daemon
//! can. It listens on a
//! Unix stream socket and serves the existing MCP protocol on each accepted
//! connection. Who is asking is decided here, from the socket and nowhere
//! else.
//!
//! ## Who is asking
//!
//! The daemon takes the peer's user id from the kernel (`SO_PEERCRED`,
//! [`crate::peer::peer_uid`]) and looks it up in the principal map from the
//! configuration file. A user id that maps to nothing is sent one fixed
//! host-written line and disconnected before a byte of its input is read.
//! Nothing a client sends can name, change or influence the principal: the
//! connection's principal is fixed when it is accepted and handed to the
//! S.A.W. with each call by the daemon's own code.
//!
//! Unix only. Linux only: `SO_PEERCRED` is read through `rustix`.
//!
//! ## One thread owns the S.A.W.
//!
//! The host, the readings, the cross-check pairs, the outbox writer and
//! every principal's latch live on one thread (the *unit thread*). A
//! connection thread reads and frames lines ([`crate::frame`]), runs the
//! MCP server for its connection, and for a tool call sends the principal
//! and the call to the unit thread and waits. So two connections see the
//! same readings, an instrument is polled only by the host's own schedule,
//! and the outbox has one writer, with no lock to get wrong. The S.A.W.
//! thread ticks the host when an instrument is due and not on any caller's
//! account.
//!
//! ## One latch per principal
//!
//! [`crate::latch::PrincipalLatches`], on the unit thread. A taint returned
//! to any connection of a principal is on that principal's latch for all its
//! connections, now and later, and on nobody else's. Handles (`rd-N`) stay
//! per connection, as the single-process mode had them.
//!
//! ## Bounds
//!
//! - Lines: 64 KiB ([`crate::frame::MAX_LINE`]), refused whole when longer;
//!   one 8 KiB read buffer per connection; a half-received line that waits
//!   30 s closes the connection.
//! - Replies: the envelope's own caps (host text 8 KiB, outside text 4 KiB).
//!   A reader that stops reading is cut off after 10 s of a blocked write.
//! - Connections: [`DaemonConfig::max_connections`] in all (default 16) and
//!   [`DaemonConfig::max_per_principal`] for each principal (default 4), each
//!   one thread with a 512 KiB stack. One slot is kept free for every
//!   configured principal that has none, so no principal can take the slots
//!   another needs (the configuration is refused when there are more
//!   principals than `max_connections`). An unmapped user or a connection
//!   over a limit costs the accept loop one short write.
//! - Quiet: a connection is never closed for being quiet. When a principal
//!   that holds a connection needs another place (it is at its own limit, or
//!   the S.A.W. has none left for it), its own longest-idle connection is
//!   closed with a host-written reason and the new one takes the place; no
//!   other principal's connection is ever closed for it ([`crate::slots`]).
//!   The replaced connection is closed at once from the accept path (reason
//!   line, then both directions shut) and stays counted against the total
//!   until its thread ends, so threads and descriptors never exceed the
//!   connection limit, except that in a full unit the replaced connection's
//!   place passes to its successor at once (one such hand-over per principal
//!   at a time: the limit plus the number of principals at most, R369-22); a
//!   principal may replace 4 connections a second, and is refused with a
//!   fixed line beyond that. The reason line to the replaced connection is
//!   sent without waiting, so a client that never reads cannot hold up the
//!   accept loop.
//! - State: the state directory and everything in it must have no group or
//!   other permission bit and be the daemon's own ([`check_state_tree`]),
//!   checked at start, on the directory before every call and every tick,
//!   and over the whole tree every 30 s; a failure stops the daemon.
//! - Journal: the intent journal ([`crate::journal`]) is opened in the state
//!   directory at start, after the state tree checks and the boot counter. If
//!   it cannot be opened the daemon still starts: the error is kept and
//!   logged, reads continue, `plan` answers `journal_unavailable`, and the journal
//!   refuses writes.
//! - One daemon per state directory: an exclusive `flock` on
//!   `<state>/daemon.lock`, held for the daemon's life.
//! - A panic on the unit thread ends the daemon (R369-5): the unit thread
//!   catches it only to print one fixed line, then returns, `serve` returns
//!   an error and the process exits non-zero, so systemd restarts it with the
//!   latch record intact. It is not contained and carried on from, because
//!   the host and the outbox may be half-way through a change and every
//!   principal shares them; nothing is sent for the call that panicked, so
//!   there is no taint to lose.
//! - Pace: one message per 10 ms per connection.
//! - Handles: at most 256 per connection (the store's own cap), each a copy
//!   of one instrument's kept readings, so the most one connection can hold
//!   is 256 times the readings kept per instrument; `history` in the
//!   configuration (default 64) is the lever. Each `rd-N` is also kept in the
//!   handle index in the state directory ([`crate::handles`]), a pointer into
//!   the reading store: at most 256 per principal and 4096 in all, 8 MiB at
//!   most, and a principal resolves only its own, also after a restart.
//! - A call waits at most 60 s for the unit thread.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::Value;

use sawbones_mcp::store::Store;
use sawbones_mcp::{too_long_reply, Backend, Progress, Server, ToolResult};

use sawbones_instrument::{Clock, SystemClock};
use sawbones_telemetry::Level;

use crate::config::Config;
use crate::daemon_config::{gid_in_group_file, DaemonConfig, GroupSpec, Principal};
use crate::frame::{Event, LineReader, Pacer, MIN_MESSAGE_GAP, PARTIAL_LINE_LIMIT};
use crate::host::Host;
use crate::latch::{read_record, PrincipalLatches};
use crate::outbox::{OutboxSink, StatedClock};
use crate::peer::{check_dir_chain, check_state_tree, current_uid, peer_uid, PathProblem};
use crate::readers::real_opener_in;
use crate::slots::{Decision, Slots};
use crate::store::{ReadingStore, StoreConfig, StoreRecorder};
use crate::tools::{self, Bench, Snapshot, INSTRUCTIONS, SERVER_NAME};
use crate::wait;

/// How long a blocked read waits before the connection looks at its flags.
const READ_POLL: Duration = Duration::from_secs(1);
/// How long a write may stay blocked before the reader is cut off.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a call waits for the unit thread.
const CALL_BOUND: Duration = Duration::from_secs(60);
/// The longest the unit thread sleeps between looks at the host.
const MAX_WAIT: Duration = Duration::from_millis(1000);
/// How often the unit thread checks the whole state tree.
const STATE_SWEEP: Duration = Duration::from_secs(30);
/// The lock file in the state directory.
const LOCK_FILE: &str = "daemon.lock";
/// A connection thread's stack.
const STACK: usize = 512 * 1024;
/// The largest `/etc/group` read.
const GROUP_FILE_MAX: u64 = 1024 * 1024;

/// What an unmapped user is told. A fixed JSON-RPC error line.
pub const REFUSED_UNMAPPED: &str = r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32001,"message":"refused: the user running this connection is not a principal of this S.A.W."}}"#;
/// What a connection over a limit is told.
pub const REFUSED_BUSY: &str = r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32003,"message":"refused: too many connections for this principal, or for the S.A.W."}}"#;
/// What a principal is told when it replaces its connections too fast.
pub const REFUSED_TOO_FAST: &str = r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32005,"message":"refused: this principal is opening replacement connections too fast; wait a moment"}}"#;
const UNIT_GONE: &str = "the S.A.W. host is not running; this connection is closing";
/// What a call gets when the taint its reply would carry could not be
/// recorded. Host-written, fixed.
const RECORD_REFUSED: &str = "refused: this reply would carry outside text, and the host could not record that you read it (the latch record is not writable), so none was sent; orient says whether the record can be written";
const UNIT_SLOW: &str = "the S.A.W. host did not answer in time";

/// Why the daemon would not start or stopped. Host-written; no path text and
/// nothing from a peer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DaemonError {
    /// Not Linux.
    #[error("the daemon runs on Linux only")]
    Platform,
    /// The directory above the socket or the state directory failed a check.
    #[error("the {what} directory failed its check: {why}")]
    Directory {
        /// Which one.
        what: &'static str,
        /// The reason.
        why: PathProblem,
    },
    /// The socket could not be made as configured.
    #[error("the socket could not be set up: {0}")]
    Socket(&'static str),
    /// The socket could not be given to its group; says which of the two
    /// causes it was, and the operating system's error number.
    #[error("the socket could not be set up: {0} (error {1})")]
    SocketGroup(&'static str, i32),
    /// The host could not be built.
    #[error("the host could not be started: {0}")]
    Host(String),
    /// The unit thread ended.
    #[error("the unit thread ended; the daemon is stopping")]
    UnitEnded,
    /// An operating-system error.
    #[error("an operating-system error: {0}")]
    Io(String),
    /// The socket path lies inside the state directory.
    #[error("the socket path is inside the state directory; put the socket in its own directory (the state directory's tree is checked, and a socket is not part of it)")]
    SocketInState,
    /// Another daemon holds the state directory, or the lock could not be
    /// taken.
    #[error("the state directory is in use by another daemon, or its lock could not be taken")]
    Locked,
    /// A principal that must not be one.
    #[error("a principal is mapped to {0}, which must not be a principal")]
    BadPrincipalUid(&'static str),
}

fn io_err(e: &io::Error) -> DaemonError {
    DaemonError::Io(e.kind().to_string())
}

/// The time limits of the daemon's connections. The defaults are what
/// production runs with; tests shorten them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tuning {
    /// How long a blocked read waits before the connection looks at its flags.
    pub read_poll: Duration,
    /// How long a write may stay blocked before the reader is cut off.
    pub write_timeout: Duration,
    /// How long a line may stay half-received.
    pub partial_line_limit: Duration,
    /// The least time between two messages of one connection.
    pub min_gap: Duration,
    /// How often the whole state tree is checked.
    pub state_sweep: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning {
            read_poll: READ_POLL,
            write_timeout: WRITE_TIMEOUT,
            partial_line_limit: PARTIAL_LINE_LIMIT,
            min_gap: MIN_MESSAGE_GAP,
            state_sweep: STATE_SWEEP,
        }
    }
}

/// Where the owner's allowed-signers file is when `--config-allowed-signers`
/// is not given.
pub const DEFAULT_ALLOWED_SIGNERS: &str = "/etc/sawbones/config_allowed_signers";

/// What the daemon is started with.
#[derive(Debug, Clone)]
pub struct Settings {
    /// The daemon's part of the configuration.
    pub config: DaemonConfig,
    /// The state directory: the outbox, the captures and the latch record.
    pub state_dir: PathBuf,
    /// The connection time limits.
    pub tuning: Tuning,
    /// Where the configuration file is: its signature is `<path>.sig`.
    /// `None` (the daemon was not started from a file) leaves the
    /// configuration unsigned.
    pub config_path: Option<PathBuf>,
    /// The owner's allowed-signers file for the configuration's signature:
    /// the daemon's `--config-allowed-signers` argument, never a key in the
    /// file it vouches for (#496). `None` leaves the configuration unsigned.
    pub allowed_signers: Option<PathBuf>,
    /// This unit's id: the daemon's `--unit-id` argument. A signature counts
    /// only if the signed `unit_id` is this (#497). `None` leaves the
    /// configuration unsigned (`no_unit_id`).
    pub unit_id: Option<String>,
    /// Development and tests only (`--allow-own-uid`): lets the daemon's own
    /// user id (and uid 0 when it runs as root) be a principal, so a test can
    /// be both the daemon and its client. The unit never sets it; a check in
    /// `ci/check_systemd_unit.sh` fails if it does.
    pub allow_own_uid: bool,
}

/// What a [`Req::Call`] asks of the unit thread.
enum Job {
    /// Run a tool.
    Tool { name: String, arguments: Value },
    /// Build the result of a `wait_for` the connection thread drove.
    WaitFinish(Result<(wait::Spec, wait::Report), wait::Refusal>),
}

enum Req {
    Call {
        conn: u64,
        principal: Principal,
        job: Job,
        reply: SyncSender<ToolResult>,
    },
    /// One quick look for a `wait_for` (see [`crate::wait`]): never waits.
    WaitCheck {
        sources: Vec<String>,
        since: Vec<Option<i64>>,
        reply: SyncSender<Result<(Vec<wait::Sample>, u64), usize>>,
    },
    /// Reload the configuration file (hot attach, detach and driver swap).
    Reload {
        reply: SyncSender<Result<Vec<String>, String>>,
    },
    Stop,
}

struct Inner {
    map_config: DaemonConfig,
    tuning: Tuning,
    tx: SyncSender<Req>,
    stop: AtomicBool,
    bench_ended: AtomicBool,
    next_conn: AtomicU64,
    counts: Mutex<Slots>,
    /// When the daemon started: the zero of the connections' activity clock.
    began: Instant,
    /// Connections that have ended; the unit thread drops their stores.
    closed: Arc<Mutex<Vec<u64>>>,
    /// How many connections the unit thread holds a store for.
    stores: Arc<AtomicUsize>,
    socket: PathBuf,
}

/// A running daemon, listening.
pub struct Daemon {
    listener: UnixListener,
    inner: Arc<Inner>,
    bench: Option<JoinHandle<()>>,
    /// Holds the lock on the state directory.
    _lock: std::fs::File,
}

impl fmt::Debug for Daemon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Daemon")
            .field("socket", &self.inner.socket)
            .finish_non_exhaustive()
    }
}

/// A handle that can stop a daemon from another thread (tests and the
/// binary's own shutdown path).
#[derive(Clone)]
pub struct Stopper {
    inner: Arc<Inner>,
}

impl Stopper {
    /// How many connections the unit thread holds a handle store for (a
    /// store is dropped within about a second of its connection ending).
    #[must_use]
    pub fn stores_held(&self) -> usize {
        self.inner.stores.load(Ordering::SeqCst)
    }

    /// Asks the daemon to reload its configuration file now, as a reload
    /// request in the state directory does (the same checks: the signature,
    /// a serial above the running one, nothing changed but instruments).
    /// Returns the report lines of an applied reload, or why it was refused.
    ///
    /// # Errors
    ///
    /// The reason the reload was refused, or that the unit thread is gone.
    pub fn reload(&self) -> Result<Vec<String>, String> {
        let (reply, answer) = mpsc::sync_channel(1);
        self.inner
            .tx
            .send(Req::Reload { reply })
            .map_err(|_| "the unit thread is gone".to_owned())?;
        answer
            .recv_timeout(Duration::from_secs(120))
            .map_err(|_| "the unit thread did not answer".to_owned())?
    }

    /// Asks the daemon to stop: the unit thread ends, connections close
    /// within a second and [`Daemon::serve`] returns.
    pub fn stop(&self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        let _ = self.inner.tx.try_send(Req::Stop);
        // Wake the accept loop.
        let _ = UnixStream::connect(&self.inner.socket);
    }
}

impl Daemon {
    /// Builds the host on the unit thread with `make_host`, opens every
    /// port once (one tick), then makes the socket and listens.
    ///
    /// Nothing is listening until the ports have been opened, so no caller
    /// can be served before the S.A.W. is up, and nothing that connects
    /// causes an open.
    ///
    /// # Errors
    ///
    /// [`DaemonError`] when a directory fails its check, the socket cannot
    /// be made exactly as configured, or the host cannot be built.
    pub fn start<F>(settings: Settings, make_host: F) -> Result<Daemon, DaemonError>
    where
        F: FnOnce() -> Result<Host, String> + Send + 'static,
    {
        if !cfg!(target_os = "linux") {
            return Err(DaemonError::Platform);
        }
        // First of all: every file this process makes from here on (the
        // outbox, the node id, captures, the latch record, the socket) is
        // private unless it asks for more.
        set_private_umask();
        let me = current_uid();
        if settings.config.socket.starts_with(&settings.state_dir) {
            return Err(DaemonError::SocketInState);
        }
        check_principal_uids(&settings.config, me, settings.allow_own_uid)?;
        check_dir_chain(&settings.state_dir, me)
            .map_err(|why| DaemonError::Directory { what: "state", why })?;
        check_state_tree(&settings.state_dir, me)
            .map_err(|why| DaemonError::Directory { what: "state", why })?;
        let lock = take_lock(&settings.state_dir, me)?;
        let parent = settings
            .config
            .socket
            .parent()
            .ok_or(DaemonError::Socket("the socket path has no directory"))?;
        check_dir_chain(parent, me).map_err(|why| DaemonError::Directory {
            what: "socket",
            why,
        })?;

        let (tx, rx) = mpsc::sync_channel::<Req>(64);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let names: Vec<String> = settings
            .config
            .principals
            .principals()
            .map(|p| p.as_str().to_owned())
            .collect();
        let closed: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
        let stores: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));
        let ctx = UnitCtx {
            principals: names,
            state_dir: settings.state_dir.clone(),
            config_path: settings.config_path.clone(),
            allowed_signers: settings.allowed_signers.clone(),
            unit_id: settings.unit_id.clone(),
            principal_entries: settings.config.principal_entries(),
            me,
            sweep: settings.tuning.state_sweep,
            closed: Arc::clone(&closed),
            held: Arc::clone(&stores),
        };
        let bench = std::thread::Builder::new()
            .name("unit".to_owned())
            .spawn(move || {
                // A panic here ends the daemon, on purpose: see the bounds.
                let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    unit_thread(make_host, &ctx, &rx, &ready_tx);
                }));
                if ran.is_err() {
                    crate::sawdlog::log(
                        Level::Error,
                        "unit.panicked",
                        "the unit thread panicked; the daemon is stopping",
                    );
                }
            })
            .map_err(|e| io_err(&e))?;
        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(m)) => {
                let _ = bench.join();
                return Err(DaemonError::Host(m));
            }
            Err(_) => return Err(DaemonError::UnitEnded),
        }

        let listener = match bind_socket(&settings.config, me) {
            Ok(l) => l,
            Err(e) => {
                let _ = tx.send(Req::Stop);
                let _ = bench.join();
                return Err(e);
            }
        };
        let socket = settings.config.socket.clone();
        let names_for_slots: Vec<Principal> =
            settings.config.principals.principals().cloned().collect();
        let (max_total, max_per) = (
            settings.config.max_connections,
            settings.config.max_per_principal,
        );
        let inner = Arc::new(Inner {
            map_config: settings.config,
            tuning: settings.tuning,
            tx,
            stop: AtomicBool::new(false),
            bench_ended: AtomicBool::new(false),
            next_conn: AtomicU64::new(1),
            counts: Mutex::new(Slots::new(names_for_slots, max_total, max_per)),
            began: Instant::now(),
            closed,
            stores,
            socket,
        });
        Ok(Daemon {
            listener,
            inner,
            bench: Some(bench),
            _lock: lock,
        })
    }

    /// A handle that stops this daemon.
    #[must_use]
    pub fn stopper(&self) -> Stopper {
        Stopper {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Where it listens.
    #[must_use]
    pub fn socket(&self) -> &Path {
        &self.inner.socket
    }

    /// Accepts connections until stopped, or until the unit thread ends
    /// (an error: the daemon must not keep a socket open with nothing
    /// behind it). Removes the socket file on the way out.
    ///
    /// # Errors
    ///
    /// [`DaemonError::UnitEnded`] when the unit thread stopped by itself.
    pub fn serve(mut self) -> Result<(), DaemonError> {
        let watcher = {
            let inner = Arc::clone(&self.inner);
            let handle = self.bench.take();
            std::thread::Builder::new()
                .name("unit-watch".to_owned())
                .spawn(move || {
                    if let Some(h) = handle {
                        let _ = h.join();
                    }
                    if !inner.stop.load(Ordering::SeqCst) {
                        inner.bench_ended.store(true, Ordering::SeqCst);
                        inner.stop.store(true, Ordering::SeqCst);
                        let _ = UnixStream::connect(&inner.socket);
                    }
                })
                .map_err(|e| io_err(&e))?
        };
        for incoming in self.listener.incoming() {
            if self.inner.stop.load(Ordering::SeqCst) {
                break;
            }
            match incoming {
                Ok(stream) => accept(&self.inner, stream),
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
        remove_own_socket(&self.inner.socket);
        let _ = self.inner.tx.try_send(Req::Stop);
        let ended = self.inner.bench_ended.load(Ordering::SeqCst);
        let _ = watcher.join();
        if ended {
            Err(DaemonError::UnitEnded)
        } else {
            Ok(())
        }
    }
}

/// The host the daemon runs: the real readers, on the system clock, with the
/// export outbox in `state_dir`. Built on the unit thread (the host is not
/// `Send`), so it is a function to call there.
///
/// # Errors
///
/// A message when a `mark_set` or `power_declared` date is later than the
/// system clock's date (#498); the type also leaves room for a reader that
/// cannot be built.
pub fn real_host(config: Config, state_dir: &Path) -> Result<Host, String> {
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    // A mark or power date later than the unit clock's date is refused
    // before any port is opened (#498).
    config
        .check_dates_at(clock.now().as_unix_nanos())
        .map_err(|e| e.to_string())?;
    let stated = StatedClock::new(Arc::clone(&clock), config.time_source);
    let heartbeat = Duration::from_secs(config.heartbeat_s);
    let dir = state_dir.to_path_buf();
    let opener_clock = Arc::clone(&clock);
    let attach_clock = Arc::clone(&opener_clock);
    let mut host = Host::new(config, clock, move |c| {
        real_opener_in(c, Arc::clone(&opener_clock), Some(dir.clone()))
    });
    // A reload (a newly signed configuration, #534) opens and admits with the
    // same real readers.
    host.set_attacher(Box::new(crate::readers::RealAttacher::new(
        attach_clock,
        Some(state_dir.to_path_buf()),
    )));
    // If the outbox cannot open, the S.A.W. still serves readings and
    // orient says the outbox is off.
    match OutboxSink::open(state_dir, stated, heartbeat) {
        Ok(sink) => host.set_sink(Box::new(sink)),
        Err(e) => crate::sawdlog::log(
            Level::Warn,
            "outbox.unavailable",
            &format!("{e}; serving without the outbox"),
        ),
    }
    // The persistent reading store. If it cannot be opened (a state directory
    // that is not private, a full disk), the S.A.W. still serves readings.
    match ReadingStore::open(state_dir, current_uid(), StoreConfig::default(), host.now()) {
        Ok(mut store) => {
            // The unit thread must never wait for the disk: syncs are made
            // by a thread of their own.
            if let Err(e) = store.start_background_sync() {
                crate::sawdlog::log(
                    Level::Warn,
                    "store.sync_local",
                    &format!("{e}; the reading store syncs on the unit thread"),
                );
            }
            host.set_recorder(Box::new(StoreRecorder::new(store)));
        }
        Err(e) => crate::sawdlog::log(
            Level::Warn,
            "store.unavailable",
            &format!("{e}; serving without the reading store"),
        ),
    }
    Ok(host)
}

/// Principals must not be root, the daemon's own user (its `busctl` and
/// `ethtool` children run as it) or `nobody` (what `PrivateUsers=` would
/// turn every peer into), except with `allow_own_uid` and only for the
/// daemon's own user id.
fn check_principal_uids(
    config: &DaemonConfig,
    me: u32,
    allow_own: bool,
) -> Result<(), DaemonError> {
    const NOBODY: u32 = 65534;
    for (uid, _) in config.principals.entries() {
        if allow_own && uid == me {
            continue;
        }
        if uid == 0 {
            return Err(DaemonError::BadPrincipalUid("root (user id 0)"));
        }
        if uid == me {
            return Err(DaemonError::BadPrincipalUid("the daemon's own user id"));
        }
        if uid == NOBODY {
            return Err(DaemonError::BadPrincipalUid("nobody (user id 65534)"));
        }
    }
    Ok(())
}

/// Takes the one exclusive lock on the state directory, or says another
/// daemon has it. The file is the daemon's own, 0600, never a link.
///
/// Public so the single-process development mode (`--state-dir`) takes the
/// same lock: it and a daemon must never share a state directory.
///
/// # Errors
///
/// [`DaemonError::Locked`].
pub fn take_state_lock(state_dir: &Path) -> Result<std::fs::File, DaemonError> {
    take_lock(state_dir, current_uid())
}

/// Makes every file this process creates from now on private unless it asks
/// for more (umask 077). The daemon and the development mode call it before
/// they create anything.
pub fn set_private_umask() {
    #[cfg(target_os = "linux")]
    {
        rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
    }
}

fn take_lock(state_dir: &Path, me: u32) -> Result<std::fs::File, DaemonError> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = state_dir.join(LOCK_FILE);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc_o_nofollow())
        .open(&path)
        .map_err(|_| DaemonError::Locked)?;
    let m = file.metadata().map_err(|_| DaemonError::Locked)?;
    if !m.file_type().is_file() || m.uid() != me || m.mode() & 0o077 != 0 {
        return Err(DaemonError::Locked);
    }
    #[cfg(target_os = "linux")]
    {
        rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive)
            .map_err(|_| DaemonError::Locked)?;
    }
    Ok(file)
}

#[cfg(target_os = "linux")]
const fn libc_o_nofollow() -> i32 {
    rustix::fs::OFlags::NOFOLLOW.bits() as i32
}
#[cfg(not(target_os = "linux"))]
const fn libc_o_nofollow() -> i32 {
    0
}

/// The cheap check made before every call and every tick: the state
/// directory itself is still the daemon's and has no group or other bit.
fn state_dir_closed(dir: &Path, me: u32) -> bool {
    std::fs::symlink_metadata(dir)
        .is_ok_and(|m| m.is_dir() && m.uid() == me && m.mode() & 0o077 == 0)
}

#[cfg(target_os = "linux")]
fn has_effective_group(g: u32) -> bool {
    rustix::process::getegid().as_raw() == g
}
#[cfg(not(target_os = "linux"))]
fn has_effective_group(_g: u32) -> bool {
    false
}

#[cfg(target_os = "linux")]
fn in_group(g: u32) -> bool {
    has_effective_group(g)
        || rustix::process::getgroups()
            .map(|v| v.iter().any(|x| x.as_raw() == g))
            .unwrap_or(false)
}
#[cfg(not(target_os = "linux"))]
fn in_group(_g: u32) -> bool {
    false
}

fn remove_own_socket(path: &Path) {
    if let Ok(m) = std::fs::symlink_metadata(path) {
        if m.file_type().is_socket() && m.uid() == current_uid() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Makes the listening socket exactly as configured, or refuses.
///
/// The directory above it has been checked. The socket is made under a
/// umask that leaves it owner-only, then given its group and its mode, then
/// looked at again: only the configured group and mode are ever reachable,
/// and nothing is reachable in between.
fn bind_socket(config: &DaemonConfig, me: u32) -> Result<UnixListener, DaemonError> {
    let path = &config.socket;
    match std::fs::symlink_metadata(path) {
        Ok(m) => {
            if !m.file_type().is_socket() {
                return Err(DaemonError::Socket(
                    "the socket path exists and is not a socket",
                ));
            }
            if m.uid() != me {
                return Err(DaemonError::Socket(
                    "an old socket there is not this user's",
                ));
            }
            match UnixStream::connect(path) {
                Ok(_) => {
                    return Err(DaemonError::Socket(
                        "another daemon is already listening there",
                    ))
                }
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                    std::fs::remove_file(path).map_err(|e| io_err(&e))?;
                }
                Err(_) => {
                    return Err(DaemonError::Socket(
                        "an old socket there could not be tested",
                    ))
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(DaemonError::Socket(
                "the socket path could not be looked at",
            ))
        }
    }
    let gid = match &config.socket_group {
        None => None,
        Some(GroupSpec::Gid(g)) => Some(*g),
        Some(GroupSpec::Name(n)) => Some(group_id(n)?),
    };
    #[cfg(target_os = "linux")]
    {
        rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
    }
    let listener = UnixListener::bind(path).map_err(|e| io_err(&e))?;
    let finish = || -> Result<(), DaemonError> {
        if let Some(g) = gid {
            // A socket made by this process already has its effective group;
            // nothing needs to be given away (the unit sets Group= to the
            // socket's group, so no chown call, which its system-call filter
            // refuses, is made). Otherwise a process may give a file it owns
            // to a group it is a member of, with no capability.
            if !has_effective_group(g) {
                std::os::unix::fs::lchown(path, None, Some(g)).map_err(|e| {
                    let code = e.raw_os_error().unwrap_or(0);
                    if in_group(g) {
                        DaemonError::SocketGroup(
                            "the daemon is in the socket's group but the system refused to hand the socket over (a system-call filter or sandbox on chown?)",
                            code,
                        )
                    } else {
                        DaemonError::SocketGroup(
                            "the daemon's user is not in the socket's group (list it in the unit's SupplementaryGroups= or make it the unit's Group=)",
                            code,
                        )
                    }
                })?;
            }
        }
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(config.socket_mode))
            .map_err(|e| io_err(&e))?;
        let m = std::fs::symlink_metadata(path).map_err(|e| io_err(&e))?;
        let right_group = gid.is_none_or(|g| m.gid() == g);
        if !m.file_type().is_socket()
            || m.uid() != me
            || !right_group
            || m.mode() & 0o7777 != config.socket_mode
        {
            return Err(DaemonError::Socket(
                "the socket's owner, group or mode is not what was configured",
            ));
        }
        Ok(())
    };
    if let Err(e) = finish() {
        remove_own_socket(path);
        return Err(e);
    }
    Ok(listener)
}

fn group_id(name: &str) -> Result<u32, DaemonError> {
    use std::io::Read;
    let f = std::fs::File::open("/etc/group").map_err(|e| io_err(&e))?;
    let mut text = String::new();
    f.take(GROUP_FILE_MAX)
        .read_to_string(&mut text)
        .map_err(|e| io_err(&e))?;
    gid_in_group_file(&text, name).ok_or(DaemonError::Socket("the socket's group does not exist"))
}

/// The unit thread: builds the host, opens every port once, then serves
/// calls and ticks the host when an instrument is due.
/// What the unit thread is given besides its host.
struct UnitCtx {
    principals: Vec<String>,
    state_dir: PathBuf,
    config_path: Option<PathBuf>,
    allowed_signers: Option<PathBuf>,
    unit_id: Option<String>,
    principal_entries: Vec<(String, u32)>,
    me: u32,
    sweep: Duration,
    closed: Arc<Mutex<Vec<u64>>>,
    held: Arc<AtomicUsize>,
}

fn unit_thread<F>(
    make_host: F,
    ctx: &UnitCtx,
    rx: &Receiver<Req>,
    ready: &SyncSender<Result<(), String>>,
) where
    F: FnOnce() -> Result<Host, String>,
{
    let UnitCtx {
        principals,
        state_dir,
        config_path,
        allowed_signers,
        unit_id,
        principal_entries,
        me,
        sweep,
        closed,
        held,
    } = ctx;
    let (me, sweep) = (*me, *sweep);
    let state_dir: &Path = state_dir;
    let unit_started = Instant::now();
    let mut host = match make_host() {
        Ok(h) => h,
        Err(m) => {
            let _ = ready.send(Err(m));
            return;
        }
    };
    // The one open of every configured port.
    host.tick();
    // The owner's signature on the configuration, checked once, here, with
    // the state directory already vetted. Whatever the outcome the daemon
    // serves (read-only); `orient` says which it is.
    let signed = match config_path {
        Some(path) => {
            let config = host.config();
            let text = crate::canonical::canonical_with(config, principal_entries);
            let sig_path = crate::config_sig::signature_path(path);
            crate::config_sig::verify_config(&crate::config_sig::Request {
                canonical: &text,
                sig_path: &sig_path,
                allowed_signers: allowed_signers.as_deref(),
                state_dir,
                signed_unit_id: config.unit_id.as_ref().map(|b| b.as_str()),
                daemon_unit_id: unit_id.as_deref(),
                serial: config.config_serial,
            })
        }
        None => crate::config_sig::ConfigSigned::unsigned(
            crate::config_sig::UnsignedReason::NoAllowedSigners,
        ),
    };
    let mut bench = Bench::served(host);
    bench.set_config_signed(signed);
    // The version epoch is a boot counter kept in the state directory, made
    // durable before the first token is served; the clock is not trusted
    // (#380). If it cannot be kept, a random epoch stands in and
    // `orient` says so.
    let boot = crate::epoch::boot_epoch(state_dir, me);
    if !boot.persisted {
        crate::sawdlog::log(
            Level::Warn,
            "boot.counter",
            "the boot counter in the state directory cannot be read or written; version tokens use a random epoch",
        );
    }
    bench.set_version_ledger(Box::new(crate::shape::MemoryLedger::with_epoch(boot.epoch)));
    bench.set_epoch_persisted(boot.persisted);
    // The engine's file journal lives in the state directory, behind the same
    // fence as the reading store. The legacy journal is fenced first (a
    // settled one is set aside, anything else keeps writes refused); plan ids
    // of this run start above every id an earlier run could have made: from
    // the persisted boot count, else a random start. If the journal cannot be
    // started the daemon still starts: reads continue, `orient` says why, and
    // every write is refused (`session_query {idempotency_key}` says the
    // journal is unavailable).
    let state = crate::engine::startup::start(
        state_dir,
        me,
        boot.epoch,
        crate::engine::first_after(boot.epoch, boot.persisted, crate::epoch::random_u64()),
    );
    if let Some(line) = state.orient_line() {
        crate::sawdlog::log(Level::Info, "engine.journal", &line);
    }
    bench.set_engine_journal(state);
    match crate::driver_log::DriverLog::open(state_dir) {
        Ok(log) => bench.set_driver_log(log),
        Err(e) => crate::sawdlog::log(
            Level::Warn,
            "driver_record.unavailable",
            &format!("the driver record could not be opened ({e}); driver events are not recorded"),
        ),
    }
    bench.observe();
    // `rd-N` handles are kept in the state directory and resolved from the
    // reading store, so they survive a restart and a number is never reused
    // (#417). If the index cannot be kept, reads return no handle.
    bench.set_handle_backend(Box::new(crate::handles::PersistentHandles::open(
        state_dir, me,
    )));
    bench.maintain_handles();
    let mut latches = PrincipalLatches::new(
        principals.iter().map(String::as_str),
        read_record(state_dir, me),
        Some(state_dir.to_path_buf()),
    );
    if ready.send(Ok(())).is_err() {
        return;
    }
    let mut stores: BTreeMap<u64, Store<Snapshot>> = BTreeMap::new();
    let mut swept = Instant::now();
    loop {
        // The state directory is the daemon's alone. If a group or other bit
        // has appeared on it, or anywhere in it, stop (before any call or
        // tick touches it); systemd's restart then meets the start check.
        if !state_dir_closed(state_dir, me)
            || (swept.elapsed() >= sweep && {
                swept = Instant::now();
                check_state_tree(state_dir, me).is_err()
            })
        {
            crate::sawdlog::log(
                Level::Error,
                "state_dir.reachable",
                "the state directory is reachable by group or others; the daemon is stopping",
            );
            return;
        }
        poll_reload_request(&mut bench, ctx);
        poll_diag_request(&bench, ctx, unit_started);
        match rx.recv_timeout(wait(bench.host())) {
            Ok(Req::Reload { reply }) => {
                let _ = reply.send(do_reload(&mut bench, ctx));
            }
            Ok(Req::WaitCheck {
                sources,
                since,
                reply,
            }) => {
                let epoch = bench.host().inventory_epoch();
                let _ = reply.send(
                    wait::check(bench.host(), &sources, &since).map(|samples| (samples, epoch)),
                );
            }
            Ok(Req::Call {
                conn,
                principal,
                job,
                reply,
            }) => {
                bench.set_record_state(latches.record_failing(), latches.write_failures);
                // Every principal's latch state, for `orient` (host data only).
                bench.set_principal_latches(latches.summaries());
                let out = match latches.get_mut(principal.as_str()) {
                    Some(latch) => {
                        let store = stores.entry(conn).or_default();
                        let out = match &job {
                            Job::Tool { name, arguments } => bench.call_tool_result_as(
                                principal.as_str(),
                                latch,
                                store,
                                name,
                                arguments.clone(),
                            ),
                            Job::WaitFinish(outcome) => {
                                bench.wait_finish_as(principal.as_str(), latch, store, outcome)
                            }
                        };
                        if latches.after_call(principal.as_str()) {
                            out
                        } else {
                            // The reply holds outside text whose taint is not
                            // on disk: a restart would forget it. Say so, and
                            // send none of it: neither half (the structured
                            // half holds the same values as the text).
                            ToolResult::text_only(RECORD_REFUSED.to_owned(), true)
                        }
                    }
                    None => ToolResult::text_only("no latch for this principal".to_owned(), true),
                };
                let _ = reply.send(out);
            }
            Ok(Req::Stop) | Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if let Ok(mut c) = closed.lock() {
            for conn in c.drain(..) {
                stores.remove(&conn);
            }
        }
        held.store(stores.len(), Ordering::SeqCst);
        if let Some(due) = bench.host().next_due() {
            if due.nanos_since(bench.host().now()) <= 0 {
                bench.host_mut().tick();
                bench.record_driver_events();
                bench.observe();
                bench.maintain_handles();
            }
        }
        for line in bench.host_mut().metrics_lines() {
            sawbones_telemetry::emit_line(sawbones_telemetry::global_filter(), &line);
        }
        // A driver flood that went quiet is reported, and its budget freed.
        for line in sawbones_driver_host::logline::idle_budget_lines(std::time::Instant::now()) {
            sawbones_telemetry::emit_line(sawbones_telemetry::global_filter(), &line);
        }
    }
}

/// The file a reload is asked for with, in the state directory: one line,
/// a nonce of 1 to 64 letters and digits. The reply is [`RELOAD_REPORT`].
pub const RELOAD_REQUEST: &str = "reload.request";
/// The answer to a reload request: the nonce, `applied` or `refused`, then
/// the report lines.
pub const RELOAD_REPORT: &str = "reload.report";

/// Reloads the configuration file the daemon was started from: attaches the
/// instruments it adds, detaches the ones it drops, swaps the drivers it moves
/// to a new version.
///
/// The order is the safe one. The file is read; what it changes is planned
/// (a serial not above the running one, or a change to anything but the
/// instruments' drivers, is refused here, before the signature check can
/// record anything); the owner's signature is verified exactly as at start;
/// only then is anything touched.
fn do_reload(bench: &mut Bench, ctx: &UnitCtx) -> Result<Vec<String>, String> {
    let Some(path) = &ctx.config_path else {
        return Err("the daemon was not started from a configuration file".to_owned());
    };
    let (config, daemon) = crate::daemon_config::load(path)
        .map_err(|e| format!("refused: the configuration cannot be read: {e}"))?;
    if daemon.principal_entries() != ctx.principal_entries {
        return Err(
            "refused: the principals changed, which needs a restart of sawd (nothing was changed)"
                .to_owned(),
        );
    }
    bench
        .host()
        .plan_reload(&config)
        .map_err(|why| why.to_string())?;
    let text = crate::canonical::canonical_with(&config, &ctx.principal_entries);
    let sig_path = crate::config_sig::signature_path(path);
    let signed = crate::config_sig::verify_config(&crate::config_sig::Request {
        canonical: &text,
        sig_path: &sig_path,
        allowed_signers: ctx.allowed_signers.as_deref(),
        state_dir: &ctx.state_dir,
        signed_unit_id: config.unit_id.as_ref().map(|b| b.as_str()),
        daemon_unit_id: ctx.unit_id.as_deref(),
        serial: config.config_serial,
    });
    if let crate::config_sig::ConfigSigned::Unsigned { reason } = &signed {
        return Err(format!(
            "refused: the new configuration's signature was not accepted ({reason:?}); nothing was changed"
        ));
    }
    let report = bench
        .apply_reload(config, signed)
        .map_err(|why| why.to_string())?;
    Ok(report.lines())
}

/// `sawd reload`: asks the running daemon, through its state directory, to
/// reload its configuration file, and waits for its answer. Returns whether it
/// was applied, and the report lines. Must run as the daemon's own user (the
/// state directory is closed to everyone else).
///
/// # Errors
///
/// Why no answer was obtained: the directory is not the caller's, a request is
/// already waiting, or the daemon did not answer in time.
pub fn request_reload(state_dir: &Path, wait_for: Duration) -> Result<(bool, Vec<String>), String> {
    let body = ask_daemon(state_dir, RELOAD_REQUEST, RELOAD_REPORT, wait_for)?;
    let mut lines = body.lines();
    let applied = lines.next() == Some("applied");
    Ok((applied, lines.map(str::to_owned).collect()))
}

/// The file `sawd diag` asks with: the same kind of request as
/// [`RELOAD_REQUEST`] (one line, a nonce). The reply is [`DIAG_REPORT`].
pub const DIAG_REQUEST: &str = "diag.request";
/// The answer to a diag request: the nonce on the first line, then the text.
pub const DIAG_REPORT: &str = "diag.report";

/// `sawd diag`: asks the running daemon, through its state directory, for a
/// plain-text dump of its state, and waits for it. Read-only: the daemon
/// changes nothing. Must run as the daemon's own user, like
/// [`request_reload`].
///
/// # Errors
///
/// Why no answer was obtained: the directory is not the caller's, a request is
/// already waiting, or the daemon did not answer in time.
pub fn request_diag(state_dir: &Path, wait_for: Duration) -> Result<String, String> {
    ask_daemon(state_dir, DIAG_REQUEST, DIAG_REPORT, wait_for)
}

/// Leaves a request file (a fresh nonce, mode 0600) in the state directory and
/// waits for the report that begins with the same nonce. Returns what follows
/// the nonce line. The directory must belong to the caller.
fn ask_daemon(
    state_dir: &Path,
    request_name: &str,
    report_name: &str,
    wait_for: Duration,
) -> Result<String, String> {
    let me = current_uid();
    let meta = std::fs::metadata(state_dir)
        .map_err(|e| format!("the state directory cannot be read: {e}"))?;
    if meta.uid() != me {
        return Err("the state directory is not this user's; run as the daemon's user".to_owned());
    }
    let nonce = format!("{:016x}", crate::epoch::random_u64());
    let request = state_dir.join(request_name);
    let report = state_dir.join(report_name);
    let _ = std::fs::remove_file(&report);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts.open(&request)
        .and_then(|mut f| f.write_all(format!("{nonce}\n").as_bytes()))
        .map_err(|e| format!("the request cannot be made: {e}"))?;
    let began = Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(&report) {
            if let Some((first, rest)) = text.split_once('\n') {
                if first == nonce {
                    let _ = std::fs::remove_file(&report);
                    return Ok(rest.to_owned());
                }
            }
        }
        if began.elapsed() >= wait_for {
            let _ = std::fs::remove_file(&request);
            return Err("the daemon did not answer in time".to_owned());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Takes a request file out of the state directory, if there is one: `None`
/// when there is none, `Some(None)` when there is one that is not a plain file
/// of the daemon's own user, private, short, with a nonce of 1 to 64 letters
/// and digits, `Some(Some(nonce))` otherwise. The file is removed either way.
fn take_request(state_dir: &Path, name: &str, me: u32) -> Option<Option<String>> {
    let path = state_dir.join(name);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    let nonce = if meta.file_type().is_file()
        && meta.uid() == me
        && meta.mode() & 0o077 == 0
        && meta.len() <= 128
    {
        std::fs::read_to_string(&path)
            .ok()
            .map(|t| t.lines().next().unwrap_or("").trim().to_owned())
            .filter(|n| (1..=64).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_alphanumeric()))
    } else {
        None
    };
    let _ = std::fs::remove_file(&path);
    Some(nonce)
}

/// Writes a report atomically (a private temporary file, then a rename). Any
/// file or link already at the temporary name is removed first, and the file
/// is made new (`O_EXCL`, `O_NOFOLLOW`, mode 0600), so a planted link is never
/// followed and nothing is truncated through it.
fn write_report(state_dir: &Path, report_name: &str, text: &str) {
    use std::os::unix::fs::OpenOptionsExt as _;
    let tmp = state_dir.join(format!("{report_name}.tmp"));
    let _ = std::fs::remove_file(&tmp);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc_o_nofollow())
        .open(&tmp)
        .and_then(|mut f| f.write_all(text.as_bytes()));
    if written.is_ok() {
        let _ = std::fs::rename(&tmp, state_dir.join(report_name));
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// Answers a reload request left in the state directory, if there is one.
/// The directory is the daemon's alone, so the request comes from the daemon's
/// own user; what it asks is still judged in full by [`do_reload`], and the
/// owner's signature, not the request, is what allows a change.
fn poll_reload_request(bench: &mut Bench, ctx: &UnitCtx) {
    let Some(nonce) = take_request(&ctx.state_dir, RELOAD_REQUEST, ctx.me) else {
        return;
    };
    let (nonce, answer) = match nonce {
        Some(n) => (n, do_reload(bench, ctx)),
        None => (
            "none".to_owned(),
            Err("refused: the reload request is not a plain file of the daemon's own user with a nonce".to_owned()),
        ),
    };
    let mut text = format!("{nonce}\n");
    match answer {
        Ok(lines) => {
            text.push_str("applied\n");
            for l in lines {
                text.push_str(&l);
                text.push('\n');
            }
        }
        Err(why) => {
            text.push_str("refused\n");
            text.push_str(&why);
            text.push('\n');
        }
    }
    write_report(&ctx.state_dir, RELOAD_REPORT, &text);
}

/// Answers a diag request left in the state directory, if there is one, with
/// the text of [`build_diag`]. The same access rules as a reload request (the
/// directory is the daemon's alone, the file must be the daemon's own user's),
/// and it changes nothing: it only reads. The answer goes to a file in the
/// state directory, never over the MCP socket.
fn poll_diag_request(bench: &Bench, ctx: &UnitCtx, started: Instant) {
    // A request that is not valid gets no answer (the asker times out).
    let Some(Some(nonce)) = take_request(&ctx.state_dir, DIAG_REQUEST, ctx.me) else {
        return;
    };
    let text = crate::diag::render(&build_diag(bench, started));
    write_report(&ctx.state_dir, DIAG_REPORT, &format!("{nonce}\n{text}"));
}

/// What the daemon knows of itself and each instrument, for `sawd diag`.
fn build_diag(bench: &Bench, started: Instant) -> crate::diag::Diag {
    let host = bench.host();
    crate::diag::Diag {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        uptime_s: started.elapsed().as_secs(),
        config_serial: host.config().config_serial,
        config: crate::diag::signed_word(bench.config_signed()),
        journal: bench.journal_line().map(str::to_owned),
        store: host.recorder_status(),
        outbox: host.sink_status(),
        instruments: host.slots().iter().map(|s| s.diag()).collect(),
    }
}

/// How long until the next instrument is due, at most [`MAX_WAIT`].
fn wait(host: &Host) -> Duration {
    let Some(due) = host.next_due() else {
        return MAX_WAIT;
    };
    let ns = due.nanos_since(host.now()).max(0);
    Duration::from_nanos(u64::try_from(ns).unwrap_or(0)).min(MAX_WAIT)
}

/// Decides one accepted connection: who it is, whether there is room, and
/// then a thread for it.
fn accept(inner: &Arc<Inner>, stream: UnixStream) {
    if inner.stop.load(Ordering::SeqCst) {
        return;
    }
    let uid = match peer_uid(&stream) {
        Ok(u) => u,
        Err(_) => return,
    };
    let Some(principal) = inner.map_config.principals.of_uid(uid).cloned() else {
        refuse(stream, REFUSED_UNMAPPED);
        return;
    };
    let conn = inner.next_conn.fetch_add(1, Ordering::SeqCst);
    let evict = Arc::new(AtomicBool::new(false));
    let handle = stream.try_clone().ok();
    let decision = {
        let Ok(mut c) = inner.counts.lock() else {
            return;
        };
        c.admit(&principal, conn, now_ms(inner), Arc::clone(&evict), handle)
    };
    match decision {
        Decision::Admit => {}
        Decision::Evict { handle, .. } => close_replaced(handle),
        Decision::Refuse => {
            refuse(stream, REFUSED_BUSY);
            return;
        }
        Decision::TooFast => {
            refuse(stream, REFUSED_TOO_FAST);
            return;
        }
    }
    let guard = ConnGuard {
        inner: Arc::clone(inner),
        principal: principal.clone(),
        conn,
    };
    let for_thread = Arc::clone(inner);
    let spawned = std::thread::Builder::new()
        .name(format!("conn-{conn}"))
        .stack_size(STACK)
        .spawn(move || {
            let _guard = guard;
            connection(&for_thread, stream, &principal, conn, &evict);
        });
    if spawned.is_err() {
        // The closure (and its guard) dropped with the failed spawn.
    }
}

/// Closes a replaced connection from the accept path, whatever its thread is
/// doing: the fixed reason line, then both directions shut, so a write it is
/// blocked in fails at once and its peer sees the end at once. The thread
/// ends by itself on its next read or write.
///
/// The reason is sent in one `send` that never waits (`MSG_DONTWAIT`): a
/// client that sends requests and never reads fills its socket, and a waiting
/// write here would hold up the accept loop (twice 200 ms were measured). A
/// client in that state is closed without the reason line.
fn close_replaced(handle: Option<UnixStream>) {
    let Some(h) = handle else {
        return;
    };
    let mut line = CLOSED_FOR_NEWER.as_bytes().to_vec();
    line.push(b'\n');
    send_without_waiting(&h, &line);
    let _ = h.shutdown(std::net::Shutdown::Both);
}

/// One non-blocking `send` of `bytes`, never waiting; with a nearly full
/// socket buffer it may send only a part of the line, and the peer is closed
/// right after either way. The socket's own blocking mode is untouched: the
/// flag is per call, because the handle shares its open file with the
/// connection's thread.
#[cfg(target_os = "linux")]
fn send_without_waiting(h: &UnixStream, bytes: &[u8]) {
    let _ = rustix::net::send(
        h,
        bytes,
        rustix::net::SendFlags::DONTWAIT | rustix::net::SendFlags::NOSIGNAL,
    );
}

#[cfg(not(target_os = "linux"))]
fn send_without_waiting(h: &UnixStream, bytes: &[u8]) {
    // The daemon only runs on Linux; this keeps the crate building elsewhere.
    let _ = (h, bytes);
}

/// Counts a connection while it lives and tells the unit thread when it
/// ends.
struct ConnGuard {
    inner: Arc<Inner>,
    principal: Principal,
    conn: u64,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        if let Ok(mut closed) = self.inner.closed.lock() {
            closed.push(self.conn);
        }
        if let Ok(mut c) = self.inner.counts.lock() {
            c.remove(&self.principal, self.conn);
        }
    }
}

/// Milliseconds since the daemon started, the connections' activity clock.
fn now_ms(inner: &Inner) -> u64 {
    u64::try_from(inner.began.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// What a connection is told when its principal's newer connection took its
/// place. A fixed JSON-RPC error line.
pub const CLOSED_FOR_NEWER: &str = r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32004,"message":"closed: this principal opened another connection and this was its longest idle one"}}"#;

fn refuse(mut stream: UnixStream, line: &str) {
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
    let _ = stream.write_all(line.as_bytes());
    let _ = stream.write_all(b"\n");
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

/// The MCP backend of one connection: constants for the lists, the S.A.W.
/// thread for the calls. It holds the principal the daemon decided on.
struct ConnBackend<'a> {
    inner: &'a Inner,
    /// Set when this connection was replaced (#416 review): a wait running on
    /// it ends at once instead of polling the S.A.W. for up to 110 s.
    evict: &'a AtomicBool,
    tx: SyncSender<Req>,
    conn: u64,
    principal: Principal,
}

impl ConnBackend<'_> {
    /// One request to the unit thread and its answer, within [`CALL_BOUND`].
    fn ask<T>(&self, make: impl FnOnce(SyncSender<T>) -> Req) -> Result<T, ToolResult> {
        let (reply, answer) = mpsc::sync_channel(1);
        if self.tx.send(make(reply)).is_err() {
            return Err(ToolResult::text_only(UNIT_GONE.to_owned(), true));
        }
        match answer.recv_timeout(CALL_BOUND) {
            Ok(r) => Ok(r),
            Err(RecvTimeoutError::Timeout) => {
                Err(ToolResult::text_only(UNIT_SLOW.to_owned(), true))
            }
            Err(RecvTimeoutError::Disconnected) => {
                Err(ToolResult::text_only(UNIT_GONE.to_owned(), true))
            }
        }
    }

    fn call_job(&self, job: Job) -> ToolResult {
        let make = |reply| Req::Call {
            conn: self.conn,
            principal: self.principal.clone(),
            job,
            reply,
        };
        self.ask(make).unwrap_or_else(|e| e)
    }
}

/// A `wait_for` on a connection thread: the unit thread is asked for quick
/// checks and is never held for the wait.
impl wait::WaitPort for ConnBackend<'_> {
    fn check(
        &mut self,
        sources: &[String],
        since: &[Option<i64>],
    ) -> Result<Result<(Vec<wait::Sample>, u64), usize>, ToolResult> {
        self.ask(|reply| Req::WaitCheck {
            sources: sources.to_vec(),
            since: since.to_vec(),
            reply,
        })
    }

    fn finish(&mut self, outcome: Result<(wait::Spec, wait::Report), wait::Refusal>) -> ToolResult {
        self.call_job(Job::WaitFinish(outcome))
    }

    fn pause(&mut self, d: Duration) -> bool {
        // In slices, so a stopping daemon is not held for a whole wait, and
        // the connection counts as active while it waits.
        let until = Instant::now() + d;
        loop {
            if self.inner.stop.load(Ordering::SeqCst) || self.evict.load(Ordering::SeqCst) {
                return false;
            }
            touch(self.inner, &self.principal, self.conn);
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
    }
}

impl Backend for ConnBackend<'_> {
    fn server_name(&self) -> &'static str {
        SERVER_NAME
    }

    fn instructions(&self) -> &'static str {
        INSTRUCTIONS
    }

    fn tools_list(&self) -> Value {
        tools::list()
    }

    fn has_tool(&self, name: &str) -> bool {
        tools::has_tool(name)
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> (String, bool) {
        let r = self.call_tool_result(name, arguments);
        (r.text, r.is_error)
    }

    fn call_tool_result(&mut self, name: &str, arguments: Value) -> ToolResult {
        self.call_tool_progress(name, arguments, None)
    }

    fn call_tool_progress(
        &mut self,
        name: &str,
        arguments: Value,
        progress: Option<&mut dyn FnMut(Progress)>,
    ) -> ToolResult {
        if name == "wait_for" {
            return wait::drive(self, &arguments, progress);
        }
        self.call_job(Job::Tool {
            name: name.to_owned(),
            arguments,
        })
    }
}

fn touch(inner: &Inner, principal: &Principal, conn: u64) {
    if let Ok(mut c) = inner.counts.lock() {
        c.touch(principal, conn, now_ms(inner));
    }
}

/// Serves one connection until it closes, misbehaves or the daemon stops.
fn connection(
    inner: &Inner,
    stream: UnixStream,
    principal: &Principal,
    conn: u64,
    evict: &AtomicBool,
) {
    let tuning = inner.tuning;
    if stream.set_read_timeout(Some(tuning.read_poll)).is_err()
        || stream
            .set_write_timeout(Some(tuning.write_timeout))
            .is_err()
    {
        return;
    }
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut out = stream;
    let mut reader = LineReader::new(read_half);
    let mut server = Server::with_backend(ConnBackend {
        inner,
        evict,
        tx: inner.tx.clone(),
        conn,
        principal: principal.clone(),
    });
    let mut pacer = Pacer::new(tuning.min_gap);
    loop {
        if inner.stop.load(Ordering::SeqCst) {
            return;
        }
        if evict.load(Ordering::SeqCst) {
            // The accept path already wrote the reason and shut the socket.
            return;
        }
        let event = match reader.read_event() {
            Ok(e) => e,
            Err(_) => return,
        };
        let reply = match event {
            Event::Eof => return,
            Event::Idle => {
                if reader
                    .partial_for()
                    .is_some_and(|t| t > tuning.partial_line_limit)
                {
                    return;
                }
                continue;
            }
            Event::TooLong => {
                touch(inner, principal, conn);
                std::thread::sleep(pacer.delay());
                Some(too_long_reply())
            }
            Event::Line(line) => {
                touch(inner, principal, conn);
                std::thread::sleep(pacer.delay());
                // Notifications of the call (progress) go out in order,
                // before its reply.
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
        };
        if let Some(reply) = reply {
            if out
                .write_all(reply.as_bytes())
                .and_then(|()| out.write_all(b"\n"))
                .and_then(|()| out.flush())
                .is_err()
            {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, OpenOptionsExt as _};

    /// A fresh private directory, synthetic, removed by the caller.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sawd-report-{name}-{}-{:016x}",
            std::process::id(),
            crate::epoch::random_u64()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    #[test]
    fn a_symlink_at_the_request_is_removed_without_an_answer_and_not_followed() {
        let dir = scratch("reqlink");
        let target = dir.join("target");
        std::fs::write(&target, "abc123\n").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&target, dir.join(DIAG_REQUEST)).unwrap();
        let got = take_request(&dir, DIAG_REQUEST, current_uid());
        assert_eq!(got, Some(None), "taken, and not a valid request");
        assert!(dir.join(DIAG_REQUEST).symlink_metadata().is_err());
        assert!(target.exists(), "the target is left alone");
    }

    #[test]
    fn a_fifo_at_the_request_is_removed_without_an_answer_and_not_opened() {
        let dir = scratch("reqfifo");
        let fifo = dir.join(DIAG_REQUEST);
        // The mkfifo tool: no unsafe code and no new dependency.
        let status = std::process::Command::new("mkfifo")
            .args(["-m", "600"])
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        // Would block forever if it were opened for reading.
        assert_eq!(take_request(&dir, DIAG_REQUEST, current_uid()), Some(None));
        assert!(fifo.symlink_metadata().is_err());
    }

    #[test]
    fn a_symlink_at_the_temporary_report_is_not_followed() {
        let dir = scratch("tmplink");
        let victim = dir.join("victim");
        std::fs::write(&victim, "untouched").unwrap();
        symlink(&victim, dir.join(format!("{DIAG_REPORT}.tmp"))).unwrap();
        write_report(&dir, DIAG_REPORT, "nonce\ntext\n");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");
        assert_eq!(
            std::fs::read_to_string(dir.join(DIAG_REPORT)).unwrap(),
            "nonce\ntext\n"
        );
        let m = std::fs::symlink_metadata(dir.join(DIAG_REPORT)).unwrap();
        assert!(m.file_type().is_file());
        assert_eq!(m.mode() & 0o077, 0, "private");
        assert!(!dir.join(format!("{DIAG_REPORT}.tmp")).exists());
    }

    #[test]
    fn a_stale_temporary_report_is_replaced_not_truncated_in_place() {
        let dir = scratch("tmpstale");
        let tmp = dir.join(format!("{RELOAD_REPORT}.tmp"));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true).mode(0o644);
        std::io::Write::write_all(&mut opts.open(&tmp).unwrap(), b"old old old old").unwrap();
        write_report(&dir, RELOAD_REPORT, "new");
        assert_eq!(
            std::fs::read_to_string(dir.join(RELOAD_REPORT)).unwrap(),
            "new"
        );
        assert_eq!(
            std::fs::symlink_metadata(dir.join(RELOAD_REPORT))
                .unwrap()
                .mode()
                & 0o077,
            0
        );
    }
}
