//! The brain's side, with real `ssh-keygen` for the signature and a fake
//! for the order of checks.

use sawbones_approval_helper::*;
use std::path::{Path, PathBuf};
use std::process::Command;

const SSH_KEYGEN: &str = "/usr/bin/ssh-keygen";
const ED: &[&str] = &["ssh-ed25519"];

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn dir(tag: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("sawbones-av-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

fn keygen(d: &Path, name: &str) -> (PathBuf, String) {
    let key = d.join(name);
    assert!(Command::new(SSH_KEYGEN)
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .status()
        .unwrap()
        .success());
    let public = std::fs::read_to_string(key.with_extension("pub")).unwrap();
    let mut w = public.split_whitespace();
    let (t, b) = (w.next().unwrap(), w.next().unwrap());
    (key, format!("{t} {b}"))
}

fn sign(key: &Path, ns: &str, msg: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut c = Command::new(SSH_KEYGEN)
        .args(["-Y", "sign", "-n", ns, "-f"])
        .arg(key)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(msg).unwrap();
    c.wait_with_output().unwrap().stdout
}

struct Bench {
    _d: Dir,
    keys: Vec<(Kind, PathBuf)>,
    signers: PathBuf,
}

fn bench(tag: &str) -> Bench {
    let d = dir(tag);
    let mut text = String::new();
    let mut keys = Vec::new();
    for k in Kind::ALL {
        let (path, public) = keygen(&d.0, k.wire_name());
        text.push_str(&format!(
            "owner namespaces=\"{}\" {public}\n",
            k.namespace()
        ));
        keys.push((k, path));
    }
    let signers = d.0.join("allowed_signers");
    std::fs::write(&signers, text).unwrap();
    Bench {
        _d: d,
        keys,
        signers,
    }
}

fn pending(kind: Kind) -> Pending {
    let port = kind.names_a_port();
    let raw = RawRequest {
        kind: kind.wire_name().into(),
        bench_id: "bench-1".into(),
        request_id: "rq-1".into(),
        digest_hex: "cd".repeat(32),
        power: port.then(|| "none".to_string()),
        mark: port.then(|| "ask".to_string()),
        life_left_ms: 120_000,
    };
    Pending {
        request: raw.check("rq-1").unwrap(),
        raised_at_ms: 1_000,
    }
}

fn verifier(b: &Bench) -> Verifier<SshKeygenCheck, MemoryLedger> {
    Verifier {
        check: SshKeygenCheck::new(SSH_KEYGEN, &b.signers, ED),
        ledger: MemoryLedger::default(),
    }
}

fn key_of(b: &Bench, k: Kind) -> &Path {
    &b.keys.iter().find(|(x, _)| *x == k).unwrap().1
}

#[test]
fn a_good_approval_of_each_kind_verifies_once() {
    let b = bench("good");
    let mut v = verifier(&b);
    for k in Kind::ALL {
        let p = pending(k);
        let st = statement(&p.request, Counter::new(1));
        let sig = sign(key_of(&b, k), k.namespace(), &st);
        let ok = v.verify(&p, 1, &sig, 2_000).unwrap();
        assert_eq!((ok.kind, ok.counter), (k, 1));
        // The same approval again is a replay.
        assert!(matches!(
            v.verify(&p, 1, &sig, 2_000),
            Err(VerifyRefusal::Counter(LedgerError::NotAbove))
        ));
    }
}

#[test]
fn regression_452_a_key_of_one_kind_cannot_approve_another() {
    let b = bench("cross");
    let mut v = verifier(&b);
    let p = pending(Kind::RootWindow);
    let st = statement(&p.request, Counter::new(1));
    // The send key signing a root-window statement, in its own namespace and
    // in the root window's namespace: both fail.
    for ns in [Kind::SerialSend.namespace(), Kind::RootWindow.namespace()] {
        let sig = sign(key_of(&b, Kind::SerialSend), ns, &st);
        assert!(v.verify(&p, 1, &sig, 2_000).is_err(), "{ns}");
    }
}

#[test]
fn regression_452_an_approval_for_another_request_or_counter_fails() {
    let b = bench("other");
    let mut v = verifier(&b);
    let p = pending(Kind::SerialSend);
    let mut other = p.clone();
    other.request.digest = [9; 32];
    let sig = sign(
        key_of(&b, Kind::SerialSend),
        Kind::SerialSend.namespace(),
        &statement(&other.request, Counter::new(1)),
    );
    assert!(matches!(
        v.verify(&p, 1, &sig, 2_000),
        Err(VerifyRefusal::Signature(CheckError::Rejected))
    ));
    // Signed for counter 1 but claimed as counter 2.
    let sig1 = sign(
        key_of(&b, Kind::SerialSend),
        Kind::SerialSend.namespace(),
        &statement(&p.request, Counter::new(1)),
    );
    assert!(v.verify(&p, 2, &sig1, 2_000).is_err());
}

#[test]
fn regression_452_a_late_approval_is_refused_on_the_daemons_clock() {
    let b = bench("late");
    let mut v = verifier(&b);
    let p = pending(Kind::ConfigSign);
    let sig = sign(
        key_of(&b, Kind::ConfigSign),
        Kind::ConfigSign.namespace(),
        &statement(&p.request, Counter::new(1)),
    );
    assert!(matches!(
        v.verify(&p, 1, &sig, 1_000 + 120_000),
        Err(VerifyRefusal::Expired)
    ));
    assert!(v.verify(&p, 1, &sig, 1_000 + 119_999).is_ok());
}

#[test]
fn regression_452_a_bad_signature_does_not_burn_the_counter() {
    let b = bench("burn");
    let mut v = verifier(&b);
    let p = pending(Kind::SerialSend);
    assert!(v.verify(&p, 5, b"not a signature", 2_000).is_err());
    let sig = sign(
        key_of(&b, Kind::SerialSend),
        Kind::SerialSend.namespace(),
        &statement(&p.request, Counter::new(1)),
    );
    // Counter 1 is still open; zero never is.
    assert!(v.verify(&p, 1, &sig, 2_000).is_ok());
    assert!(v.verify(&p, 0, &sig, 2_000).is_err());
}

#[test]
fn regression_452_the_allowed_signers_file_must_bind_each_key_to_one_kind() {
    let good = "ssh-ed25519 AAAA";
    let line =
        |k: Kind, key: &str| format!("owner namespaces=\"{}\" ssh-ed25519 {key}\n", k.namespace());
    let full = |keys: [&str; 5]| -> String {
        Kind::ALL
            .iter()
            .zip(keys)
            .map(|(k, key)| line(*k, key))
            .collect()
    };
    let _ = good;
    assert!(check_allowed_signers(&full(["AAA1", "AAA2", "AAA3", "AAA4", "AAA5"]), ED).is_ok());
    // One key under two namespaces.
    assert!(check_allowed_signers(&full(["AAA1", "AAA1", "AAA3", "AAA4", "AAA5"]), ED).is_err());
    // A missing kind.
    let missing: String = Kind::ALL[..4]
        .iter()
        .map(|k| line(*k, &format!("K{}", k.wire_name().len())))
        .collect();
    assert!(check_allowed_signers(&missing, ED).is_err());
    // Two namespaces in one option, no option, a foreign namespace, a
    // wrong principal, a wrong key type, a non-ASCII space.
    let base = full(["AAA1", "AAA2", "AAA3", "AAA4", "AAA5"]);
    for bad in [
        base.replace(
            "namespaces=\"sawbones-config\"",
            "namespaces=\"sawbones-config,sawbones-serial-send\"",
        ),
        base.replace("namespaces=\"sawbones-config\" ", ""),
        base.replace("sawbones-config", "git"),
        base.replacen("owner", "someone", 1),
        base.replacen("ssh-ed25519", "ssh-rsa", 1),
        base.replacen(' ', "\u{2003}", 1),
        format!("{base}owner namespaces=\"sawbones-config\" ssh-ed25519 AAA6\n"),
    ] {
        assert!(check_allowed_signers(&bad, ED).is_err(), "{bad}");
    }
    // Production types: the Secure Enclave kind only.
    assert!(check_allowed_signers(&base, SECURITY_KEY_TYPES).is_err());
}

#[test]
fn a_missing_or_relative_program_is_unavailable_not_accepted() {
    let b = bench("prog");
    let p = pending(Kind::SerialSend);
    for prog in ["/nonexistent/ssh-keygen", "ssh-keygen"] {
        let mut v = Verifier {
            check: SshKeygenCheck::new(prog, &b.signers, ED),
            ledger: MemoryLedger::default(),
        };
        assert!(matches!(
            v.verify(&p, 1, b"x", 2_000),
            Err(VerifyRefusal::Signature(CheckError::Unavailable))
        ));
    }
}

#[test]
fn file_ledger_survives_a_restart_and_refuses_a_replay() {
    let d = dir("ledger");
    let mut a = FileCounters::new(&d.0);
    a.accept(Kind::RootWindow, 7).unwrap();
    let mut b = FileCounters::new(&d.0);
    assert!(matches!(
        b.accept(Kind::RootWindow, 7),
        Err(LedgerError::NotAbove)
    ));
    assert!(matches!(
        b.accept(Kind::RootWindow, 3),
        Err(LedgerError::NotAbove)
    ));
    b.accept(Kind::RootWindow, 8).unwrap();
    // Another kind has its own line.
    b.accept(Kind::BuildInstall, 1).unwrap();
}

#[test]
fn regression_452_a_clock_that_went_backwards_does_not_extend_the_life() {
    let b = bench("clock");
    let mut v = verifier(&b);
    let p = pending(Kind::SerialSend);
    assert!(matches!(
        v.verify(&p, 1, b"x", 999),
        Err(VerifyRefusal::Expired)
    ));
}

#[test]
fn a_refused_replay_leaves_the_counter_file_alone() {
    let d = dir("noop");
    let mut l = FileCounters::new(&d.0);
    l.accept(Kind::RootWindow, 4).unwrap();
    let path = d.0.join("root_window.counter");
    let before = std::fs::metadata(&path).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert!(l.accept(Kind::RootWindow, 4).is_err());
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        before
    );
}
