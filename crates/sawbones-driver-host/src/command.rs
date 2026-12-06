//! The `command` link (`docs/driver-contract.md`, 3.1; #534, steps 7 and 8):
//! the daemon runs one fixed command line for a driver and hands back what it
//! printed. A driver never names a program, a path or a flag: it names a
//! command on the admitted manifest and gives one typed value per slot
//! ([`sawbones_driver_protocol::CommandDecl::render`]), and the daemon builds
//! the argument vector, checks it against the family's safety table
//! ([`crate::commands`]) and runs the program whose path the *link* holds.
//!
//! What the daemon's runner does ([`ProcessExec`], today's `RunLimits` of the
//! readers it replaces): no shell, an empty environment but `LC_ALL=C`, no
//! standard input, an output cap and a wall-clock deadline, after which the
//! process is killed. It is not a sandbox: the sandbox of the program is the
//! daemon's own (`NoNewPrivileges`, its user), exactly as for the in-process
//! readers this replaced.
//!
//! A command that fails is not a refusal: the driver is told how it ended and
//! what it printed on standard error (outside text, bounded), and classifies
//! the failure itself. A refusal (the command is not on the manifest, the safety
//! table says no, a value is not accepted) is counted toward withholding like
//! a refused write.

use std::collections::{BTreeMap, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use sawbones_driver_protocol::{
    Bytes, LinkResult, RunExit, COMMAND_STDERR_MAX, COMMAND_STDOUT_MAX,
};

/// What one run may cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecLimits {
    /// Most standard output bytes kept; the process is killed past it.
    pub max_stdout_bytes: usize,
    /// Wall-clock deadline; the process is killed past it.
    pub deadline: Duration,
}

/// Why a run could not be attempted or measured. Carries no outside text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ExecError {
    /// The process could not be started.
    #[error("could not start the program: {0:?}")]
    Spawn(std::io::ErrorKind),
    /// Reading the process's output or waiting for it failed.
    #[error("could not read or wait for the program: {0:?}")]
    Io(std::io::ErrorKind),
    /// A [`ScriptedExec`] was asked for something it was not scripted for.
    #[error("command was not scripted")]
    Unscripted,
}

/// What a run produced. Both streams are outside bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutput {
    /// How it ended.
    pub exit: RunExit,
    /// At most [`ExecLimits::max_stdout_bytes`] bytes.
    pub stdout: Vec<u8>,
    /// At most [`COMMAND_STDERR_MAX`] bytes.
    pub stderr: Vec<u8>,
}

impl ExecOutput {
    /// A run that exited with code 0 and printed `stdout`.
    pub fn ok(stdout: impl Into<Vec<u8>>) -> Self {
        Self {
            exit: RunExit::Code { code: 0 },
            stdout: stdout.into(),
            stderr: Vec::new(),
        }
    }

    /// A run that exited with code 1, printed nothing and wrote `stderr`.
    pub fn failed(stderr: impl Into<Vec<u8>>) -> Self {
        Self {
            exit: RunExit::Code { code: 1 },
            stdout: Vec::new(),
            stderr: stderr.into(),
        }
    }
}

/// Runs one program with an argument vector.
pub trait CommandExec: Send {
    /// Runs `program` with `argv` to completion, the deadline or the output
    /// cap, whichever comes first.
    ///
    /// # Errors
    ///
    /// [`ExecError`]: the program could not be started or waited for.
    fn run(
        &mut self,
        program: &Path,
        argv: &[String],
        limits: &ExecLimits,
    ) -> Result<ExecOutput, ExecError>;
}

fn read_capped(
    mut pipe: impl Read + Send + 'static,
    cap: usize,
    capped: Option<Arc<AtomicBool>>,
) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut kept = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let room = cap.saturating_sub(kept.len());
                    kept.extend_from_slice(&chunk[..n.min(room)]);
                    if n > room {
                        if let Some(flag) = &capped {
                            flag.store(true, Ordering::SeqCst);
                            // The supervisor kills the process.
                            break;
                        }
                    }
                }
            }
        }
        kept
    })
}

/// The real runner: `std::process::Command`, no shell, a cleared environment
/// (only `LC_ALL=C`), no standard input, an output cap and a deadline.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessExec;

impl CommandExec for ProcessExec {
    fn run(
        &mut self,
        program: &Path,
        argv: &[String],
        limits: &ExecLimits,
    ) -> Result<ExecOutput, ExecError> {
        let mut child = Command::new(program)
            .args(argv)
            .env_clear()
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| ExecError::Spawn(e.kind()))?;
        let capped = Arc::new(AtomicBool::new(false));
        let (Some(out_pipe), Some(err_pipe)) = (child.stdout.take(), child.stderr.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ExecError::Io(std::io::ErrorKind::BrokenPipe));
        };
        let out_reader = read_capped(out_pipe, limits.max_stdout_bytes, Some(capped.clone()));
        let err_reader = read_capped(err_pipe, COMMAND_STDERR_MAX, None);

        let started = Instant::now();
        let mut forced: Option<RunExit> = None;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ExecError::Io(e.kind()));
                }
            }
            if capped.load(Ordering::SeqCst) {
                forced = Some(RunExit::OutputCapExceeded {});
            } else if started.elapsed() >= limits.deadline {
                forced = Some(RunExit::DeadlineExceeded {});
            }
            if forced.is_some() {
                let _ = child.kill();
                break child.wait().map_err(|e| ExecError::Io(e.kind()))?;
            }
            thread::sleep(Duration::from_millis(5));
        };
        let stdout = out_reader.join().unwrap_or_default();
        let stderr = err_reader.join().unwrap_or_default();
        let exit = match (forced, status.code()) {
            (Some(f), _) => f,
            (None, Some(code)) => RunExit::Code { code },
            (None, None) => RunExit::Signalled {},
        };
        // A process that wrote past the cap just before exiting.
        let exit = if forced.is_none() && capped.load(Ordering::SeqCst) {
            RunExit::OutputCapExceeded {}
        } else {
            exit
        };
        Ok(ExecOutput {
            exit,
            stdout,
            stderr,
        })
    }
}

/// One call a [`ScriptedExec`] saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeenCall {
    /// The program's path.
    pub program: PathBuf,
    /// The argument vector.
    pub argv: Vec<String>,
}

/// A runner that plays back scripted answers, for tests and the sim. Each
/// call is answered by the first scripted entry whose predicate accepts the
/// argument vector, in order of use; an answer that is not scripted is
/// [`ExecError::Unscripted`]. Every call is recorded, matched or not, so a
/// test can check that nothing else was ever asked for. Clones share the
/// record.
#[derive(Clone, Default)]
pub struct ScriptedExec {
    inner: Arc<std::sync::Mutex<ScriptState>>,
}

type Matcher = Box<dyn Fn(&[String]) -> bool + Send>;

#[derive(Default)]
struct ScriptState {
    entries: VecDeque<(Matcher, Result<ExecOutput, ExecError>, bool)>,
    seen: Vec<SeenCall>,
}

impl ScriptedExec {
    /// An empty script.
    pub fn new() -> Self {
        Self::default()
    }

    fn push(
        self,
        matcher: impl Fn(&[String]) -> bool + Send + 'static,
        answer: Result<ExecOutput, ExecError>,
        repeat: bool,
    ) -> Self {
        if let Ok(mut s) = self.inner.lock() {
            s.entries.push_back((Box::new(matcher), answer, repeat));
        }
        self
    }

    /// Answers the next call whose argument vector `matcher` accepts, once.
    pub fn once(
        self,
        matcher: impl Fn(&[String]) -> bool + Send + 'static,
        answer: Result<ExecOutput, ExecError>,
    ) -> Self {
        self.push(matcher, answer, false)
    }

    /// Answers every call whose argument vector `matcher` accepts.
    pub fn always(
        self,
        matcher: impl Fn(&[String]) -> bool + Send + 'static,
        answer: Result<ExecOutput, ExecError>,
    ) -> Self {
        self.push(matcher, answer, true)
    }

    /// Every call received so far, in order.
    pub fn calls(&self) -> Vec<SeenCall> {
        self.inner
            .lock()
            .map(|s| s.seen.clone())
            .unwrap_or_default()
    }
}

impl CommandExec for ScriptedExec {
    fn run(
        &mut self,
        program: &Path,
        argv: &[String],
        limits: &ExecLimits,
    ) -> Result<ExecOutput, ExecError> {
        let Ok(mut s) = self.inner.lock() else {
            return Err(ExecError::Unscripted);
        };
        s.seen.push(SeenCall {
            program: program.to_path_buf(),
            argv: argv.to_vec(),
        });
        let Some(at) = s.entries.iter().position(|(m, _, _)| m(argv)) else {
            return Err(ExecError::Unscripted);
        };
        let (answer, repeat) = {
            let entry = &s.entries[at];
            (entry.1.clone(), entry.2)
        };
        if !repeat {
            s.entries.remove(at);
        }
        // Honour the caps like the real runner.
        answer.map(|mut out| {
            if out.stdout.len() > limits.max_stdout_bytes {
                out.stdout.truncate(limits.max_stdout_bytes);
                out.exit = RunExit::OutputCapExceeded {};
            }
            out.stderr.truncate(COMMAND_STDERR_MAX);
            out
        })
    }
}

/// A `command` link the daemon holds for one instrument: the programs it may
/// run (by manifest name, to an absolute path), the fixed values its command
/// lines may use (an object path, an interface name), and the runner.
pub struct CommandLink {
    programs: BTreeMap<String, PathBuf>,
    fixed: BTreeMap<String, String>,
    exec: Box<dyn CommandExec>,
}

impl std::fmt::Debug for CommandLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the fixed values: an object path holds a device address.
        f.debug_struct("CommandLink")
            .field("programs", &self.programs.keys().collect::<Vec<_>>())
            .field("fixed", &self.fixed.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl CommandLink {
    /// A link that runs commands with `exec`. It runs nothing until a program
    /// is added.
    pub fn new(exec: impl CommandExec + 'static) -> Self {
        Self {
            programs: BTreeMap::new(),
            fixed: BTreeMap::new(),
            exec: Box::new(exec),
        }
    }

    /// Allows the program called `name` in manifests, at `path`, which must be
    /// absolute (a relative one is ignored, so nothing is found on a search
    /// path).
    #[must_use]
    pub fn program(mut self, name: &str, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        if path.is_absolute() {
            self.programs.insert(name.to_owned(), path);
        }
        self
    }

    /// Supplies the fixed value a manifest's `{name}` placeholder takes.
    #[must_use]
    pub fn fixed(mut self, name: &str, value: impl Into<String>) -> Self {
        self.fixed.insert(name.to_owned(), value.into());
        self
    }

    /// The fixed values, for rendering.
    pub(crate) fn fixed_values(&self) -> &BTreeMap<String, String> {
        &self.fixed
    }

    /// The path of the program a manifest calls `name`.
    pub(crate) fn path_of(&self, name: &str) -> Option<&Path> {
        self.programs.get(name).map(PathBuf::as_path)
    }

    /// Runs `argv` with `program` under `limits` and turns the outcome into
    /// the link result a driver is sent.
    pub(crate) fn run(
        &mut self,
        program: &Path,
        argv: &[String],
        limits: &ExecLimits,
    ) -> LinkResult {
        match self.exec.run(program, argv, limits) {
            Ok(out) => LinkResult::Ran {
                exit: out.exit,
                stdout: Bytes(
                    out.stdout
                        .into_iter()
                        .take(COMMAND_STDOUT_MAX)
                        .collect::<Vec<u8>>(),
                ),
                stderr: Bytes(
                    out.stderr
                        .into_iter()
                        .take(COMMAND_STDERR_MAX)
                        .collect::<Vec<u8>>(),
                ),
            },
            // Fixed words only: the kind of failure, never a path.
            Err(ExecError::Spawn(std::io::ErrorKind::NotFound)) => LinkResult::Failed {
                reason: "the program was not found".to_owned(),
            },
            Err(ExecError::Spawn(_)) => LinkResult::Failed {
                reason: "the program could not be started".to_owned(),
            },
            Err(ExecError::Io(_)) => LinkResult::Failed {
                reason: "the program's output could not be read".to_owned(),
            },
            Err(ExecError::Unscripted) => LinkResult::Failed {
                reason: "the command was not scripted".to_owned(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: ExecLimits = ExecLimits {
        max_stdout_bytes: 64,
        deadline: Duration::from_secs(10),
    };

    #[test]
    fn a_relative_program_path_is_never_kept() {
        let link = CommandLink::new(ScriptedExec::new())
            .program("busctl", "busctl")
            .program("ethtool", "/usr/sbin/ethtool");
        assert!(link.path_of("busctl").is_none());
        assert_eq!(
            link.path_of("ethtool"),
            Some(Path::new("/usr/sbin/ethtool"))
        );
    }

    #[test]
    fn the_scripted_runner_answers_in_order_records_everything_and_honours_the_cap() {
        let mut exec = ScriptedExec::new()
            .once(|a| a == ["a"], Ok(ExecOutput::ok(vec![b'x'; 100])))
            .always(|a| a == ["b"], Ok(ExecOutput::failed("no")));
        let path = Path::new("/bin/x");
        let a = exec.run(path, &["a".to_owned()], &LIMITS).unwrap();
        assert_eq!(a.stdout.len(), 64);
        assert_eq!(a.exit, RunExit::OutputCapExceeded {});
        assert_eq!(
            exec.run(path, &["a".to_owned()], &LIMITS),
            Err(ExecError::Unscripted)
        );
        for _ in 0..2 {
            assert_eq!(
                exec.run(path, &["b".to_owned()], &LIMITS).unwrap().exit,
                RunExit::Code { code: 1 }
            );
        }
        assert_eq!(exec.calls().len(), 4);
    }

    #[test]
    fn a_missing_program_is_a_failure_with_a_fixed_reason_and_no_path() {
        let mut link = CommandLink::new(ProcessExec);
        let r = link.run(
            Path::new("/nonexistent/sawbones-no-such-program"),
            &[],
            &LIMITS,
        );
        assert_eq!(
            r,
            LinkResult::Failed {
                reason: "the program was not found".to_owned()
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_real_runner_caps_output_and_enforces_the_deadline_with_an_empty_environment() {
        let mut exec = ProcessExec;
        let echo = exec
            .run(Path::new("/bin/echo"), &["hi".to_owned()], &LIMITS)
            .unwrap();
        assert_eq!(echo.exit, RunExit::Code { code: 0 });
        assert_eq!(echo.stdout, b"hi\n");
        // The environment is empty but LC_ALL=C: `env` prints exactly that.
        let env = exec.run(Path::new("/usr/bin/env"), &[], &LIMITS).unwrap();
        assert_eq!(env.stdout, b"LC_ALL=C\n");
        // No shell: a metacharacter is just an argument.
        let arg = exec
            .run(Path::new("/bin/echo"), &["a;b $HOME".to_owned()], &LIMITS)
            .unwrap();
        assert_eq!(arg.stdout, b"a;b $HOME\n");
        let flood = exec.run(Path::new("/usr/bin/yes"), &[], &LIMITS).unwrap();
        assert_eq!(flood.exit, RunExit::OutputCapExceeded {});
        assert!(flood.stdout.len() <= 64);
        let slow = exec
            .run(
                Path::new("/bin/sleep"),
                &["30".to_owned()],
                &ExecLimits {
                    max_stdout_bytes: 64,
                    deadline: Duration::from_millis(200),
                },
            )
            .unwrap();
        assert_eq!(slow.exit, RunExit::DeadlineExceeded {});
    }
}
