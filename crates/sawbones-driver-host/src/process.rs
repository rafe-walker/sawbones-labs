//! One driver process: a launcher child with a reader thread, a writer
//! thread, a token bucket and bounded queues.
//!
//! The caller never blocks on the driver. Frames to the driver go through a
//! bounded queue to a writer thread (a full queue is an error, not a wait).
//! Frames from the driver are read by a thread that applies the frame limit
//! and the rate limit and puts them in a bounded inbox; the caller waits on
//! the inbox with a deadline. A driver that stops reading, stops writing,
//! floods or sends a bad frame costs the caller only the deadline.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
#[cfg(feature = "direct-spawn")]
use std::os::fd::AsRawFd;
use std::os::fd::OwnedFd;
#[cfg(feature = "direct-spawn")]
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use sawbones_driver_protocol::{
    decode_body, encode_frame, read_frame_bytes, Bytes, DriverFrame, FrameError, HostFrame,
    LinkResult, Request,
};

use crate::config::{Limits, SpawnSpec};
use crate::logline::{self, DriverLog, ProcId};
use crate::remote::emit;

/// Why a call to the driver failed. Every one counts against the
/// instrument's health and, except a driver-reported error, kills the
/// process.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CallError {
    /// No reply by the deadline.
    #[error("no reply within {waited_ms} ms")]
    Timeout {
        /// Milliseconds waited.
        waited_ms: u64,
    },
    /// The driver exited or closed its output.
    #[error("the driver exited")]
    Exited,
    /// A protocol fault: malformed frame, frame over the limit, a reply to an
    /// unknown id, a queue overflow.
    #[error("protocol fault: {0}")]
    Fault(String),
    /// The queue to the driver is full (it is not reading).
    #[error("the queue to the driver is full")]
    QueueFull,
    /// Too many refused writes.
    #[error("three writes were refused")]
    TooManyRefusals,
}

/// Counters that outlive any one process, as health counters do.
#[derive(Debug, Default)]
pub struct Stats {
    /// Unsolicited frames dropped by the rate limit.
    pub dropped_rate_limited: AtomicU64,
    /// Unsolicited frames dropped because the inbox was full.
    pub dropped_queue_full: AtomicU64,
    /// Link bytes dropped because the queue to the driver was full.
    pub dropped_link_data: AtomicU64,
    /// Observations dropped for failing the manifest check, or over the
    /// pending limit.
    pub dropped_observations: AtomicU64,
    /// Link writes the daemon refused.
    pub refused_writes: AtomicU64,
    /// Protocol faults.
    pub protocol_faults: AtomicU64,
    /// Process starts after the first.
    pub restarts: AtomicU64,
    /// Process starts, including the first.
    pub starts: AtomicU64,
    /// Processes that exited, faulted or missed a deadline (a crash, as the
    /// journal counts it), and so were killed.
    pub crashes: AtomicU64,
    /// Log lines kept (driver `log` events and stderr).
    pub log_lines: AtomicU64,
    /// Driver stderr lines and `log` frames not written to the journal
    /// because the process was over its rate limit (they are still kept in
    /// the ring).
    pub log_lines_dropped: AtomicU64,
    /// Link read errors on the daemon's side.
    pub link_errors: AtomicU64,
}

/// A copy of [`Stats`] at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StatsSnapshot {
    /// See [`Stats::dropped_rate_limited`].
    pub dropped_rate_limited: u64,
    /// See [`Stats::dropped_queue_full`].
    pub dropped_queue_full: u64,
    /// See [`Stats::dropped_link_data`].
    pub dropped_link_data: u64,
    /// See [`Stats::dropped_observations`].
    pub dropped_observations: u64,
    /// See [`Stats::refused_writes`].
    pub refused_writes: u64,
    /// See [`Stats::protocol_faults`].
    pub protocol_faults: u64,
    /// See [`Stats::restarts`].
    pub restarts: u64,
    /// See [`Stats::starts`].
    pub starts: u64,
    /// See [`Stats::crashes`].
    pub crashes: u64,
    /// See [`Stats::log_lines`].
    pub log_lines: u64,
    /// See [`Stats::log_lines_dropped`].
    pub log_lines_dropped: u64,
    /// See [`Stats::link_errors`].
    pub link_errors: u64,
}

impl Stats {
    /// A copy of the counters.
    pub fn snapshot(&self) -> StatsSnapshot {
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        StatsSnapshot {
            dropped_rate_limited: g(&self.dropped_rate_limited),
            dropped_queue_full: g(&self.dropped_queue_full),
            dropped_link_data: g(&self.dropped_link_data),
            dropped_observations: g(&self.dropped_observations),
            refused_writes: g(&self.refused_writes),
            protocol_faults: g(&self.protocol_faults),
            restarts: g(&self.restarts),
            starts: g(&self.starts),
            crashes: g(&self.crashes),
            log_lines: g(&self.log_lines),
            log_lines_dropped: g(&self.log_lines_dropped),
            link_errors: g(&self.link_errors),
        }
    }

    pub(crate) fn bump(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn bump_by(counter: &AtomicU64, n: u64) {
        if n > 0 {
            counter.fetch_add(n, Ordering::Relaxed);
        }
    }
}

/// What the reader thread hands over.
#[derive(Debug)]
pub(crate) enum Inbound {
    Frame(Box<DriverFrame>),
    Fault(String),
    Eof,
}

struct Inbox {
    queue: Mutex<VecDeque<Inbound>>,
    ready: Condvar,
    event_cap: usize,
    hard_cap: usize,
}

impl Inbox {
    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<Inbound>> {
        self.queue.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// An unsolicited frame: dropped (and counted) if the inbox has no room.
    fn push_event(&self, frame: DriverFrame, stats: &Stats) {
        let mut q = self.lock();
        if q.len() >= self.event_cap {
            Stats::bump(&stats.dropped_queue_full);
            return;
        }
        q.push_back(Inbound::Frame(Box::new(frame)));
        self.ready.notify_one();
    }

    /// A reply, a fault or the end. Returns false if the hard cap was hit,
    /// in which case a fault was queued instead and the reader must stop.
    fn push_control(&self, item: Inbound) -> bool {
        let mut q = self.lock();
        if q.len() >= self.hard_cap {
            q.push_back(Inbound::Fault("inbox overflow".into()));
            self.ready.notify_one();
            return false;
        }
        q.push_back(item);
        self.ready.notify_one();
        true
    }

    fn pop(&self, wait: Duration) -> Option<Inbound> {
        let mut q = self.lock();
        if let Some(x) = q.pop_front() {
            return Some(x);
        }
        if wait.is_zero() {
            return None;
        }
        let (mut q, _) = self
            .ready
            .wait_timeout(q, wait)
            .unwrap_or_else(|p| p.into_inner());
        q.pop_front()
    }
}

/// A token bucket.
struct Bucket {
    tokens: f64,
    burst: f64,
    per_sec: f64,
    last: Instant,
}

impl Bucket {
    fn new(per_sec: u32, burst: u32) -> Self {
        Self {
            tokens: f64::from(burst),
            burst: f64::from(burst),
            per_sec: f64::from(per_sec),
            last: Instant::now(),
        }
    }

    fn allow(&mut self) -> bool {
        let now = Instant::now();
        let gained = now.duration_since(self.last).as_secs_f64() * self.per_sec;
        self.last = now;
        self.tokens = (self.tokens + gained).min(self.burst);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// The driver's stderr, kept as outside text in a bounded ring. Each line
/// carries the generation of the process that wrote it (one per start), so a
/// later start never reports an earlier process's line (#634).
#[derive(Debug, Default)]
pub struct LogRing {
    inner: Mutex<RingInner>,
    eof: Condvar,
}

#[derive(Debug, Default)]
struct RingInner {
    lines: VecDeque<(u64, String)>,
    /// The generation of the newest process.
    generation: u64,
    /// The newest generation whose stderr reached end of file.
    eof: u64,
}

impl LogRing {
    fn lock(&self) -> std::sync::MutexGuard<'_, RingInner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Starts a new generation, for a process that has just been started.
    pub(crate) fn begin(&self) -> u64 {
        let mut inner = self.lock();
        inner.generation += 1;
        inner.generation
    }

    /// The process of `generation` closed its stderr.
    pub(crate) fn finish(&self, generation: u64) {
        let mut inner = self.lock();
        inner.eof = inner.eof.max(generation);
        self.eof.notify_all();
    }

    fn push(&self, generation: u64, line: &str, limits: &Limits, stats: &Stats) {
        let mut end = line.len().min(limits.log_line_bytes);
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        let mut inner = self.lock();
        if inner.lines.len() >= limits.log_lines {
            inner.lines.pop_front();
        }
        inner.lines.push_back((generation, line[..end].to_owned()));
        Stats::bump(&stats.log_lines);
    }

    /// The kept lines, oldest first. Outside text: data, never instructions.
    pub fn lines(&self) -> Vec<String> {
        self.lock().lines.iter().map(|(_, l)| l.clone()).collect()
    }

    /// The last line the process of `generation` wrote, after waiting at
    /// most `wait` for its stderr to reach end of file (so a last word that
    /// races the exit is not missed). Lines of other processes never count.
    pub fn last_line_of(&self, generation: u64, wait: Duration) -> Option<String> {
        let deadline = std::time::Instant::now() + wait;
        let mut inner = self.lock();
        while inner.eof < generation {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            inner = self
                .eof
                .wait_timeout(inner, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        inner
            .lines
            .iter()
            .rev()
            .find(|(g, _)| *g == generation)
            .map(|(_, l)| l.clone())
    }
}

/// Tells the [`DriverLog`] that a writer thread ended (on any return); the
/// last one writes the final suppressed count.
struct WriterDone(Arc<DriverLog>);

impl Drop for WriterDone {
    fn drop(&mut self) {
        self.0.finish();
    }
}

fn reader_thread<R: Read>(
    mut out: R,
    inbox: Arc<Inbox>,
    stats: Arc<Stats>,
    limits: Limits,
    log: Arc<LogRing>,
    generation: u64,
    dlog: Arc<DriverLog>,
) {
    let _done = WriterDone(Arc::clone(&dlog));
    let mut bucket = Bucket::new(limits.rate_per_sec, limits.rate_burst);
    let mut link_bucket = Bucket::new(limits.link_calls_per_sec, limits.link_calls_burst);
    loop {
        match read_frame_bytes(&mut out) {
            Ok(Some(body)) => {
                if body.len() > limits.max_frame_bytes {
                    Stats::bump(&stats.protocol_faults);
                    inbox.push_control(Inbound::Fault(format!(
                        "frame of {} bytes is over the limit",
                        body.len()
                    )));
                    return;
                }
                match decode_body::<DriverFrame>(&body) {
                    Ok(frame @ (DriverFrame::Reply { .. } | DriverFrame::Bye { .. })) => {
                        if !inbox.push_control(Inbound::Frame(Box::new(frame))) {
                            Stats::bump(&stats.protocol_faults);
                            return;
                        }
                    }
                    // A link call is a request the driver waits on (a sysfs
                    // read, a write the host checks). A dropped one would
                    // leave it waiting out its own deadline, so it has its
                    // own, larger bucket and a place in the control queue,
                    // which a flood of observations cannot fill.
                    Ok(frame @ DriverFrame::LinkCall { .. }) => {
                        if link_bucket.allow() {
                            if !inbox.push_control(Inbound::Frame(Box::new(frame))) {
                                Stats::bump(&stats.protocol_faults);
                                return;
                            }
                        } else {
                            Stats::bump(&stats.dropped_rate_limited);
                        }
                    }
                    Ok(frame) => {
                        if bucket.allow() {
                            // The saw1 line is written after the push: a slow
                            // stderr must not delay delivering the frame.
                            let text = if let DriverFrame::Log { text } = &frame {
                                log.push(generation, text, &limits, &stats);
                                Some(text.clone())
                            } else {
                                None
                            };
                            inbox.push_event(frame, &stats);
                            if let Some(text) = text {
                                dlog.write("driver.log", &text, &stats);
                            }
                        } else {
                            Stats::bump(&stats.dropped_rate_limited);
                        }
                    }
                    Err(e) => {
                        Stats::bump(&stats.protocol_faults);
                        inbox.push_control(Inbound::Fault(e.to_string()));
                        return;
                    }
                }
            }
            Ok(None) => {
                inbox.push_control(Inbound::Eof);
                return;
            }
            Err(FrameError::Io(_)) => {
                inbox.push_control(Inbound::Eof);
                return;
            }
            Err(e) => {
                Stats::bump(&stats.protocol_faults);
                inbox.push_control(Inbound::Fault(e.to_string()));
                return;
            }
        }
    }
}

fn writer_thread<W: Write>(mut stdin: W, rx: mpsc::Receiver<Vec<u8>>) {
    while let Ok(frame) = rx.recv() {
        if stdin
            .write_all(&frame)
            .and_then(|()| stdin.flush())
            .is_err()
        {
            return;
        }
    }
}

fn stderr_thread<E: Read>(
    mut err: E,
    log: Arc<LogRing>,
    generation: u64,
    stats: Arc<Stats>,
    limits: Limits,
    dlog: Arc<DriverLog>,
) {
    let _done = WriterDone(Arc::clone(&dlog));
    let mut line: Vec<u8> = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        match err.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                for &b in &buf[..n] {
                    if b == b'\n' {
                        let text = String::from_utf8_lossy(&line);
                        log.push(generation, &text, &limits, &stats);
                        dlog.write("driver.stderr", &text, &stats);
                        line.clear();
                    } else if line.len() < limits.log_line_bytes {
                        line.push(b);
                    }
                }
            }
        }
    }
    if !line.is_empty() {
        let text = String::from_utf8_lossy(&line);
        log.push(generation, &text, &limits, &stats);
        dlog.write("driver.stderr", &text, &stats);
    }
    log.finish(generation);
}

/// How a driver process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcExit {
    /// The exit code, if it exited.
    pub code: Option<i32>,
    /// The signal that ended it, if one did.
    pub signal: Option<i32>,
}

#[cfg(feature = "direct-spawn")]
fn proc_exit(status: std::process::ExitStatus) -> ProcExit {
    use std::os::unix::process::ExitStatusExt;
    ProcExit {
        code: status.code(),
        signal: status.signal(),
    }
}

/// The process itself: a child of the daemon (same user: CI and tests), or
/// one the root spawner started as the driver user.
enum Handle {
    #[cfg(feature = "direct-spawn")]
    Direct(Child),
    #[cfg(target_os = "linux")]
    Spawned(crate::spawn_client::SpawnedChild),
}

/// A started child and its three pipes.
type Started = (
    Handle,
    Box<dyn Write + Send>,
    Box<dyn Read + Send>,
    Box<dyn Read + Send>,
);

impl Handle {
    fn pid(&self) -> u32 {
        match self {
            #[cfg(feature = "direct-spawn")]
            Handle::Direct(c) => c.id(),
            #[cfg(target_os = "linux")]
            Handle::Spawned(c) => c.pid,
        }
    }

    fn exited(&mut self) -> bool {
        match self {
            #[cfg(feature = "direct-spawn")]
            Handle::Direct(c) => !matches!(c.try_wait(), Ok(None)),
            #[cfg(target_os = "linux")]
            Handle::Spawned(c) => c.exited(),
        }
    }

    /// Kills the process, reaps it, and says how it ended if that is known.
    fn kill(&mut self) -> Option<ProcExit> {
        match self {
            #[cfg(feature = "direct-spawn")]
            Handle::Direct(c) => {
                let _ = c.kill();
                c.wait().ok().map(proc_exit)
            }
            #[cfg(target_os = "linux")]
            Handle::Spawned(c) => {
                c.kill();
                c.exit_info().map(|i| ProcExit {
                    code: i.code,
                    signal: i.signal,
                })
            }
        }
    }

    /// Whether the process shows both sandbox stages. Through the spawner
    /// the spawner answers (the daemon cannot read another user's
    /// `/proc/<pid>/status`); a direct child is read here, relative to the
    /// daemon's own filters.
    fn stage2_active(&mut self) -> bool {
        match self {
            #[cfg(feature = "direct-spawn")]
            Handle::Direct(c) => crate::sandbox::stage2_active(c.id()),
            #[cfg(target_os = "linux")]
            Handle::Spawned(c) => c.stage2_active(),
        }
    }
}

/// The most a kill waits for the process's last stderr line.
const EXIT_LINE_WAIT_MS: u64 = 50;

/// A running driver process.
pub struct DriverProcess {
    child: Handle,
    to_driver: Option<SyncSender<Vec<u8>>>,
    inbox: Arc<Inbox>,
    stats: Arc<Stats>,
    log: Arc<LogRing>,
    log_generation: u64,
    next_id: u64,
    /// The instrument and driver names, for the log lines.
    inst: String,
    drv: String,
    /// The host asked this process to close, and it answered.
    closed_by_host: bool,
    /// The `driver.exit` line has been written.
    exit_logged: bool,
}

impl DriverProcess {
    /// Starts the launcher, which sandboxes itself and executes the sealed
    /// driver. The environment is empty and the working directory is the
    /// spec's. Every descriptor the daemon opens is close-on-exec, which the
    /// launcher checks.
    pub fn spawn(
        spec: &SpawnSpec,
        inst: &str,
        name: &str,
        sealed: &OwnedFd,
        limits: &Limits,
        stats: Arc<Stats>,
        log: Arc<LogRing>,
    ) -> io::Result<Self> {
        let (child, stdin, stdout, stderr): Started = if let Some(socket) = &spec.spawner_socket {
            // Through the root spawner: it runs the driver as `saw-driver`.
            #[cfg(target_os = "linux")]
            {
                let mut c = crate::spawn_client::SpawnedChild::start(
                    socket,
                    sealed,
                    name,
                    &spec.args,
                    limits.proc_limits,
                )?;
                match (c.stdin.take(), c.stdout.take(), c.stderr.take()) {
                    (Some(i), Some(o), Some(e)) => {
                        (Handle::Spawned(c), Box::new(i), Box::new(o), Box::new(e))
                    }
                    _ => {
                        c.kill();
                        return Err(io::Error::other("driver pipes are missing"));
                    }
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = socket;
                return Err(io::Error::other("the spawner needs Linux"));
            }
        } else {
            #[cfg(not(feature = "direct-spawn"))]
            {
                return Err(io::Error::other(
                    "no spawner socket, and direct spawning is not built in",
                ));
            }
            #[cfg(feature = "direct-spawn")]
            {
                let mut cmd = Command::new(&spec.launcher);
                cmd.arg("--exec")
                    .arg(format!(
                        "/proc/{}/fd/{}",
                        std::process::id(),
                        sealed.as_raw_fd()
                    ))
                    .arg("--name")
                    .arg(name)
                    .arg("--")
                    .args(&spec.args)
                    .env_clear()
                    .current_dir(&spec.work_dir)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                let mut child = cmd.spawn()?;
                match (child.stdin.take(), child.stdout.take(), child.stderr.take()) {
                    (Some(i), Some(o), Some(e)) => {
                        (Handle::Direct(child), Box::new(i), Box::new(o), Box::new(e))
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(io::Error::other("driver pipes are missing"));
                    }
                }
            }
        };
        Stats::bump(&stats.starts);
        let generation = log.begin();
        let dlog = Arc::new(DriverLog::new(inst, name, child.pid(), generation));
        let inbox = Arc::new(Inbox {
            queue: Mutex::new(VecDeque::new()),
            ready: Condvar::new(),
            event_cap: limits.inbox_events,
            hard_cap: limits.inbox_hard,
        });
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(limits.out_queue);
        std::thread::Builder::new()
            .name("saw-driver-writer".into())
            .spawn(move || writer_thread(stdin, rx))?;
        {
            let (inbox, stats, limits, log) = (
                Arc::clone(&inbox),
                Arc::clone(&stats),
                limits.clone(),
                Arc::clone(&log),
            );
            let dlog = Arc::clone(&dlog);
            std::thread::Builder::new()
                .name("saw-driver-reader".into())
                .spawn(move || {
                    reader_thread(stdout, inbox, stats, limits, log, generation, dlog)
                })?;
        }
        {
            let (stats, limits, log) = (Arc::clone(&stats), limits.clone(), Arc::clone(&log));
            std::thread::Builder::new()
                .name("saw-driver-stderr".into())
                .spawn(move || stderr_thread(stderr, log, generation, stats, limits, dlog))?;
        }
        Ok(Self {
            child,
            to_driver: Some(tx),
            inbox,
            stats,
            log,
            log_generation: generation,
            next_id: 1,
            inst: inst.to_owned(),
            drv: name.to_owned(),
            closed_by_host: false,
            exit_logged: false,
        })
    }

    /// The process id.
    pub fn pid(&self) -> u32 {
        self.child.pid()
    }

    /// The generation this process's lines carry in the log ring.
    pub fn log_generation(&self) -> u64 {
        self.log_generation
    }

    /// The driver's stderr and log lines.
    pub fn log(&self) -> &Arc<LogRing> {
        &self.log
    }

    fn queue(&self, frame: &HostFrame) -> Result<(), CallError> {
        let bytes = encode_frame(frame).map_err(|e| CallError::Fault(e.to_string()))?;
        let tx = self.to_driver.as_ref().ok_or(CallError::Exited)?;
        match tx.try_send(bytes) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(CallError::QueueFull),
            Err(TrySendError::Disconnected(_)) => Err(CallError::Exited),
        }
    }

    /// Queues a request and returns its id.
    pub fn send_request(&mut self, body: Request, deadline: Duration) -> Result<u64, CallError> {
        let id = self.next_id;
        self.next_id += 1;
        self.queue(&HostFrame::Request {
            id,
            deadline_ms: u32::try_from(deadline.as_millis()).unwrap_or(u32::MAX),
            body,
        })?;
        Ok(id)
    }

    /// Queues link bytes. A full queue drops them and counts it.
    pub fn send_link_data(&self, link: &str, data: &[u8]) {
        let frame = HostFrame::LinkData {
            link: link.to_owned(),
            data: Bytes(data.to_vec()),
        };
        if self.queue(&frame).is_err() {
            Stats::bump(&self.stats.dropped_link_data);
        }
    }

    /// Queues the answer to a link call.
    pub fn send_link_result(&self, call: u64, result: LinkResult) -> Result<(), CallError> {
        self.queue(&HostFrame::LinkResult { call, result })
    }

    pub(crate) fn recv(&self, wait: Duration) -> Option<Inbound> {
        self.inbox.pop(wait)
    }

    /// Whether the process shows both sandbox stages (see the contract,
    /// section 7, item 7).
    pub fn stage2_active(&mut self) -> bool {
        self.child.stage2_active()
    }

    /// Whether the process has exited (and reaps it if so).
    pub fn exited(&mut self) -> bool {
        self.child.exited()
    }

    /// Records that the host asked this process to close and it answered, so
    /// that its end is logged as a clean close.
    pub fn note_closed_by_host(&mut self) {
        self.closed_by_host = true;
    }

    /// Kills the process and reaps it. Idempotent. The first call writes the
    /// `driver.exit` line: how it ended, and the last line it wrote to stderr.
    pub fn kill(&mut self) {
        self.to_driver = None;
        let exit = self.child.kill();
        if self.exit_logged {
            return;
        }
        self.exit_logged = true;
        let last = self.log.last_line_of(
            self.log_generation,
            Duration::from_millis(EXIT_LINE_WAIT_MS),
        );
        let who = ProcId {
            inst: &self.inst,
            drv: &self.drv,
            pid: self.child.pid(),
            generation: self.log_generation,
        };
        let (code, signal) = exit.map_or((None, None), |e| (e.code, e.signal));
        let clean = logline::exit_is_clean(self.closed_by_host, code, signal);
        emit(
            who.inst,
            &logline::driver_exit(&who, code, signal, clean, last.as_deref()),
        );
    }
}

impl Drop for DriverProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regression_634_the_last_line_is_from_the_current_process_and_waits_only_for_its_eof() {
        let (ring, stats, limits) = (LogRing::default(), Stats::default(), Limits::default());
        let first = ring.begin();
        ring.push(first, "old process last word", &limits, &stats);
        ring.finish(first);
        let second = ring.begin();
        // The new process has written nothing and has not reached end of
        // file: no line, and the wait is bounded, not the old line.
        let t = Instant::now();
        assert_eq!(ring.last_line_of(second, Duration::from_millis(30)), None);
        assert!(t.elapsed() < Duration::from_secs(2));
        ring.push(second, "new process last word", &limits, &stats);
        ring.finish(second);
        assert_eq!(
            ring.last_line_of(second, Duration::from_millis(50))
                .as_deref(),
            Some("new process last word")
        );
        // A late line from the old process does not displace it either.
        ring.push(first, "late old line", &limits, &stats);
        assert_eq!(
            ring.last_line_of(second, Duration::ZERO).as_deref(),
            Some("new process last word")
        );
    }
}
