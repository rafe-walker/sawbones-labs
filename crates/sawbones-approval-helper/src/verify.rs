//! The brain's side (#528): check an approval against the daemon's own copy
//! of the request.
//!
//! Nothing the helper or the agent sends is trusted except the counter and
//! the signature. The statement is **rebuilt here** from the daemon's request
//! and the counter, and the signature is checked over those bytes, in the
//! namespace of the request's own kind. So an approval for one request, kind
//! or bench cannot be taken for another.

use crate::counter::{Ledger, LedgerError};
use crate::kind::Kind;
use crate::request::Request;
use crate::statement::statement;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// A request the daemon raised and is waiting on.
#[derive(Debug, Clone)]
pub struct Pending {
    /// The daemon's own copy of the request.
    pub request: Request,
    /// When it was raised, on the daemon's monotonic clock, in ms.
    pub raised_at_ms: u64,
}

/// The cryptographic check of a signature, in one namespace.
pub trait SignatureCheck {
    /// Whether `signature` is a good signature of `statement` in `namespace`
    /// by a key the brain lists for exactly that namespace.
    ///
    /// # Errors
    /// [`CheckError`] if it is not.
    fn check(&self, namespace: &str, statement: &[u8], signature: &[u8]) -> Result<(), CheckError>;
}

/// The signature was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CheckError {
    /// The signature did not verify for this namespace and statement.
    #[error("signature rejected")]
    Rejected,
    /// The check could not run (program missing, timeout, unreadable file).
    #[error("signature check could not run")]
    Unavailable,
    /// The allowed-signers file is not in the required shape.
    #[error("allowed-signers file refused")]
    BadSigners,
}

/// Why an approval was refused. Closed. A refusal changes nothing, except
/// that [`VerifyRefusal::Counter`] with a store failure may leave the counter
/// unchanged and the request still pending.
#[derive(Debug, thiserror::Error)]
pub enum VerifyRefusal {
    /// The request's life (counted on the daemon's clock) has run out.
    #[error("request expired")]
    Expired,
    /// The counter is zero, a replay, or not above the last accepted one.
    #[error("counter: {0}")]
    Counter(#[from] LedgerError),
    /// The signature was refused.
    #[error("signature: {0}")]
    Signature(#[from] CheckError),
}

/// An approval that passed every check, for one request.
#[derive(Debug, PartialEq, Eq)]
pub struct Verified {
    /// The kind approved.
    pub kind: Kind,
    /// The request approved.
    pub request_id: String,
    /// The counter accepted.
    pub counter: u64,
}

/// Verifies approvals.
#[derive(Debug)]
pub struct Verifier<C, L> {
    /// The signature check.
    pub check: C,
    /// The accepted counters, durable.
    pub ledger: L,
}

impl<C: SignatureCheck, L: Ledger> Verifier<C, L> {
    /// Checks `signature`, made over the approval with `counter`, against
    /// `pending`. Order: life, signature (over the rebuilt statement, in the
    /// request kind's namespace), then the counter is recorded durably. A
    /// bad signature never moves the counter, so spamming bad signatures
    /// cannot burn numbers; a good one is accepted once.
    ///
    /// The caller must also consume `pending` on success, so one request is
    /// approved once.
    ///
    /// # Errors
    /// A [`VerifyRefusal`].
    pub fn verify(
        &mut self,
        pending: &Pending,
        counter: u64,
        signature: &[u8],
        now_ms: u64,
    ) -> Result<Verified, VerifyRefusal> {
        // A clock that went backwards is not a longer life.
        let Some(age) = now_ms.checked_sub(pending.raised_at_ms) else {
            return Err(VerifyRefusal::Expired);
        };
        if age >= pending.request.life_ms {
            return Err(VerifyRefusal::Expired);
        }
        if counter == 0 {
            return Err(LedgerError::NotAbove.into());
        }
        let rebuilt = statement(&pending.request, crate::counter::Counter::new(counter));
        self.check
            .check(pending.request.kind.namespace(), &rebuilt, signature)?;
        self.ledger.accept(pending.request.kind, counter)?;
        Ok(Verified {
            kind: pending.request.kind,
            request_id: pending.request.request_id.clone(),
            counter,
        })
    }
}

/// Key types the brain accepts in production: the Secure Enclave kind.
pub const SECURITY_KEY_TYPES: &[&str] = &["sk-ecdsa-sha2-nistp256@openssh.com"];

/// Checks the text of an allowed-signers file. Plain printable ASCII; every
/// non-comment line is `owner namespaces="<one of ours>" <type> <base64>
/// [comment]` with a type from `key_types`; no key appears under two
/// namespaces (so no key can approve two kinds); and every kind has exactly
/// one key line.
///
/// # Errors
/// [`CheckError::BadSigners`] for anything else.
pub fn check_allowed_signers(text: &str, key_types: &[&str]) -> Result<(), CheckError> {
    if !text
        .bytes()
        .all(|b| matches!(b, b' '..=b'~' | b'\t' | b'\n'))
    {
        return Err(CheckError::BadSigners);
    }
    let mut seen: Vec<(Kind, String)> = Vec::new();
    for line in text.split('\n') {
        let line = line.trim_matches(|c| c == ' ' || c == '\t');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut w = line.split([' ', '\t']).filter(|w| !w.is_empty());
        let (Some(who), Some(opt), Some(kt), Some(b64)) = (w.next(), w.next(), w.next(), w.next())
        else {
            return Err(CheckError::BadSigners);
        };
        let ns = opt
            .strip_prefix("namespaces=\"")
            .and_then(|o| o.strip_suffix('"'))
            .ok_or(CheckError::BadSigners)?;
        let kind = Kind::ALL
            .into_iter()
            .find(|k| k.namespace() == ns)
            .ok_or(CheckError::BadSigners)?;
        let b64_ok = !b64.is_empty()
            && b64
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='));
        if who != "owner" || !key_types.contains(&kt) || !b64_ok {
            return Err(CheckError::BadSigners);
        }
        if seen.iter().any(|(k, key)| *k == kind || *key == b64) {
            return Err(CheckError::BadSigners);
        }
        seen.push((kind, b64.to_string()));
    }
    if Kind::ALL.iter().all(|k| seen.iter().any(|(s, _)| s == k)) {
        Ok(())
    } else {
        Err(CheckError::BadSigners)
    }
}

/// The real check: `ssh-keygen -Y verify`, run with no shell, an empty
/// environment, working directory `/` and a deadline.
#[derive(Debug)]
pub struct SshKeygenCheck {
    program: PathBuf,
    allowed_signers: PathBuf,
    key_types: &'static [&'static str],
}

impl SshKeygenCheck {
    /// `program` is the absolute path of `ssh-keygen`; `allowed_signers` the
    /// file; `key_types` the types it may hold ([`SECURITY_KEY_TYPES`] on a
    /// real bench). The file's shape is checked on every call; making the
    /// file unwritable by the bench process is the host's bring-up (see
    /// `docs/serial-send.md`).
    #[must_use]
    pub fn new(
        program: impl Into<PathBuf>,
        allowed_signers: impl Into<PathBuf>,
        key_types: &'static [&'static str],
    ) -> Self {
        Self {
            program: program.into(),
            allowed_signers: allowed_signers.into(),
            key_types,
        }
    }
}

struct WorkFile(PathBuf);
impl Drop for WorkFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn run(
    program: &Path,
    args: &[OsString],
    input: &[u8],
) -> Result<(Option<i32>, Vec<u8>), CheckError> {
    if !program.is_absolute() {
        return Err(CheckError::Unavailable);
    }
    let mut child = Command::new(program)
        .args(args)
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| CheckError::Unavailable)?;
    let writer = child.stdin.take().map(|mut stdin| {
        let input = input.to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        })
    });
    let (tx, rx) = mpsc::channel();
    if let Some(out) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            let _ = out.take(4096).read_to_end(&mut kept);
            let _ = tx.send(kept);
        });
    }
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if started.elapsed() < Duration::from_secs(5) => {
                std::thread::sleep(Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CheckError::Unavailable);
            }
        }
    };
    if let Some(w) = writer {
        let _ = w.join();
    }
    let out = rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| CheckError::Unavailable)?;
    Ok((status.code(), out))
}

impl SignatureCheck for SshKeygenCheck {
    fn check(&self, namespace: &str, statement: &[u8], signature: &[u8]) -> Result<(), CheckError> {
        use std::os::unix::fs::OpenOptionsExt;
        if !self.allowed_signers.is_absolute() {
            return Err(CheckError::Unavailable);
        }
        let text =
            std::fs::read_to_string(&self.allowed_signers).map_err(|_| CheckError::Unavailable)?;
        check_allowed_signers(&text, self.key_types)?;
        if !Kind::ALL.iter().any(|k| k.namespace() == namespace) {
            return Err(CheckError::Rejected);
        }
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let sig_path =
            std::env::temp_dir().join(format!("sawbones-approval-{}-{n}.sig", std::process::id()));
        let private = |path: &Path, bytes: &[u8]| -> Result<(), CheckError> {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .map_err(|_| CheckError::Unavailable)?;
            f.write_all(bytes).map_err(|_| CheckError::Unavailable)
        };
        let _guard = WorkFile(sig_path.clone());
        private(&sig_path, signature)?;
        // `ssh-keygen` reads a private copy of the text that was just
        // checked, so the file cannot be swapped between check and use.
        let signers_path = std::env::temp_dir().join(format!(
            "sawbones-approval-{}-{n}.signers",
            std::process::id()
        ));
        let _guard2 = WorkFile(signers_path.clone());
        private(&signers_path, text.as_bytes())?;
        let args: Vec<OsString> = vec![
            "-Y".into(),
            "verify".into(),
            "-f".into(),
            signers_path.into_os_string(),
            "-I".into(),
            "owner".into(),
            "-n".into(),
            namespace.into(),
            "-s".into(),
            sig_path.into_os_string(),
        ];
        let (code, out) = run(&self.program, &args, statement)?;
        let want = format!("Good \"{namespace}\" signature for owner with ");
        if code == Some(0) && String::from_utf8_lossy(&out).starts_with(&want) {
            Ok(())
        } else {
            Err(CheckError::Rejected)
        }
    }
}
