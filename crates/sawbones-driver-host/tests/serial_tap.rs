//! The listen-only serial tap driver (#534, step 6) under the daemon's
//! supervisor: the real driver code in its own process behind
//! `saw-driver-launch`, with the daemon's capturing link feeding it. The
//! daemon writes the capture file from the raw bytes it reads; the driver
//! only decodes frames into counters and has no file access. Every byte here
//! is synthetic.
#![cfg(target_os = "linux")]

use std::collections::VecDeque;
use std::io::{self, BufReader, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use saw_driver_serial_tap::sim::SimSolar;
use saw_driver_serial_tap::{LINK_NAME, MANIFEST};
use sawbones_capture::capture::{Capture, Limits as CaptureLimits};
use sawbones_capture::line::LineSettings;
use sawbones_driver_host::{
    sha256_hex, Admission, AdmittedDriver, HostLink, Limits, LinkSet, RemoteConfig,
    RemoteInstrument, SpawnSpec,
};
use sawbones_instrument::ManualClock;
use sawbones_instrument::{Clock, Instrument, InstrumentError, InstrumentKind, ListenLink};
use sawbones_mvp_host::host::DriverFacts;
use sawbones_mvp_host::taps::driver::{DriverTap, TapCapture};
use sawbones_mvp_host::taps::{CaptureState, TapSettings};
use sawbones_reading::{Ident, Observation, UtcNanos};

const DRIVER: &str = env!("CARGO_BIN_EXE_serial-tap-under-test");
const LAUNCHER: &str = env!("CARGO_BIN_EXE_saw-driver-launch");
const BOUND: Duration = Duration::from_secs(15);

/// The port, as the test controls it: chunks to deliver, one per read.
#[derive(Clone, Default)]
struct Feed(Arc<Mutex<VecDeque<Vec<u8>>>>);

impl Feed {
    fn push(&self, bytes: &[u8]) {
        self.0.lock().unwrap().push_back(bytes.to_vec());
    }
}

impl ListenLink for Feed {
    fn read(&mut self, buf: &mut [u8], _timeout: Duration) -> io::Result<usize> {
        let mut q = self.0.lock().unwrap();
        let Some(mut chunk) = q.pop_front() else {
            return Ok(0);
        };
        let n = chunk.len().min(buf.len());
        buf[..n].copy_from_slice(&chunk[..n]);
        if n < chunk.len() {
            q.push_front(chunk.split_off(n));
        }
        Ok(n)
    }
}

/// The capture file, in memory, for the test to read back.
#[derive(Clone, Default)]
struct File(Arc<Mutex<Vec<u8>>>);

impl Write for File {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl File {
    fn captured(&self) -> Vec<u8> {
        let text = self.0.lock().unwrap().clone();
        Capture::read_jsonl(BufReader::new(&text[..]), CaptureLimits::DEFAULT)
            .unwrap()
            .bytes()
    }
}

fn scratch(tag: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "saw-tap-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn admitted() -> Arc<AdmittedDriver> {
    let dir = scratch("manifest");
    let manifest_path = dir.join("manifest.json");
    std::fs::write(&manifest_path, MANIFEST).unwrap();
    Arc::new(
        AdmittedDriver::load(&Admission {
            name: "serial.tap".into(),
            version: "0.1.0".into(),
            exe_path: PathBuf::from(DRIVER),
            exe_sha256: sha256_hex(&std::fs::read(DRIVER).unwrap()),
            manifest_path,
            manifest_sha256: sha256_hex(MANIFEST.as_bytes()),
        })
        .unwrap(),
    )
}

fn settings(max_bytes: u64) -> TapSettings {
    TapSettings {
        line: LineSettings::common_9600_8n1(),
        max_duration: Duration::from_secs(3600),
        max_bytes,
    }
}

struct Rig {
    tap: DriverTap,
    file: File,
}

/// A tap over `feed`: the driver behind the daemon's capturing link.
fn rig(feed: &Feed, args: &[&str], max_bytes: u64) -> Rig {
    let clock = ManualClock::new(UtcNanos::from_unix_nanos(1_800_000_000_000_000_000));
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    let file = File::default();
    let id = Ident::new("tap").unwrap();
    let (link, capture) = TapCapture::new(
        &id,
        &settings(max_bytes),
        feed.clone(),
        file.clone(),
        &shared,
    )
    .unwrap();
    let mut config = RemoteConfig::new(
        id,
        InstrumentKind::SerialTap,
        admitted(),
        SpawnSpec {
            launcher: PathBuf::from(LAUNCHER),
            work_dir: scratch("work"),
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            spawner_socket: None,
        },
        LinkSet::new().with(LINK_NAME, HostLink::Listen(Box::new(link))),
    );
    config.limits = Limits {
        startup_deadline: Duration::from_secs(10),
        request_deadline: Duration::from_secs(10),
        close_deadline: Duration::from_millis(500),
        ..Limits::default()
    };
    config.clock = Arc::clone(&shared);
    config
        .settings
        .insert("endpoint".to_owned(), "solar@9600-8N1".to_owned());
    let remote = RemoteInstrument::new(config).unwrap();
    let mut tap = DriverTap::new(remote, capture, "solar@9600-8N1", &shared);
    tap.identify().unwrap();
    Rig { tap, file }
}

fn count(obs: &[Observation], channel: &str) -> Option<u64> {
    obs.iter()
        .find(|o| o.source_id.as_str() == format!("tap/{channel}"))
        .map(|o| o.value.text().parse().unwrap())
}

fn poll_until(
    tap: &mut DriverTap,
    what: &str,
    mut done: impl FnMut(&[Observation]) -> bool,
) -> Vec<Observation> {
    let end = Instant::now() + BOUND;
    loop {
        match tap.poll() {
            Ok(o) if done(&o) => return o,
            Ok(_) => {}
            Err(e) => panic!("{what}: {e:?}"),
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn request() -> Vec<u8> {
    SimSolar::request()
}

fn response() -> Vec<u8> {
    SimSolar::response()
}

#[test]
fn the_daemon_writes_the_capture_and_the_driver_counts_the_frames() {
    let feed = Feed::default();
    let mut rig = rig(&feed, &[], 1 << 20);
    let mut sent = Vec::new();
    for _ in 0..3 {
        // A request, a response, and a stray byte or two between.
        feed.push(&request());
        feed.push(&response());
        feed.push(&[0x00, 0xFF]);
        sent.extend(request());
        sent.extend(response());
        sent.extend([0x00, 0xFF]);
    }
    let obs = poll_until(&mut rig.tap, "the frames", |o| {
        count(o, "frames_crc_ok") >= Some(5) && count(o, "bytes") == Some(sent.len() as u64)
    });
    // The driver's two counters and the daemon's own, every one a number.
    assert!(count(&obs, "unframed_runs").is_some());
    assert_eq!(count(&obs, "chunks"), Some(9));
    assert_eq!(count(&obs, "capturing"), Some(1));
    // The capture is the raw bytes, written by the daemon.
    assert_eq!(rig.file.captured(), sent);
    assert_eq!(rig.tap.capture_state(), Some(CaptureState::Capturing));
    assert!(rig.tap.driver_run().is_some());
    assert_eq!(rig.tap.driver_crashes(), 0);
}

/// #534 step 6: the capture is the daemon's. A driver that ignores the link
/// and invents frames of its own (the sim mode) puts nothing in the capture
/// file, and the daemon's byte count stays at what it read: none.
#[test]
fn regression_534_the_capture_holds_only_what_the_daemon_read_not_what_the_driver_says() {
    let feed = Feed::default();
    let mut rig = rig(&feed, &["--sim"], 1 << 20);
    let obs = poll_until(&mut rig.tap, "the sim frames", |o| {
        count(o, "frames_crc_ok") >= Some(1)
    });
    assert_eq!(count(&obs, "bytes"), Some(0));
    assert!(count(&obs, "file_bytes").is_some());
    assert!(rig.file.captured().is_empty());
}

/// #534 step 6: the byte cap is the daemon's and exact. The capture stops on
/// the cap, the driver is given nothing past it, the tap gives one final
/// answer and then goes quiet, and the driver is not killed for it.
#[test]
fn regression_534_the_daemon_stops_the_capture_at_the_byte_cap() {
    let feed = Feed::default();
    let cap = 40;
    let mut rig = rig(&feed, &[], cap);
    for _ in 0..10 {
        feed.push(&request());
        feed.push(&response());
    }
    let obs = poll_until(&mut rig.tap, "the cap", |o| {
        count(o, "capturing") == Some(0)
    });
    assert_eq!(count(&obs, "bytes"), Some(cap));
    assert_eq!(rig.file.captured().len() as u64, cap);
    assert_eq!(
        rig.tap.capture_state(),
        Some(CaptureState::StoppedAtByteCap)
    );
    // After the final answer the tap says nothing more.
    assert_eq!(rig.tap.poll().unwrap(), Vec::new());
    assert_eq!(rig.tap.driver_crashes(), 0);
}

/// #534 step 6: a link read that fails is the daemon's error (a vanished
/// port is `Absent`), not the driver's.
#[test]
fn a_port_read_failure_is_an_error_of_the_line_and_not_of_the_driver() {
    struct Gone;
    impl ListenLink for Gone {
        fn read(&mut self, _: &mut [u8], _: Duration) -> io::Result<usize> {
            Err(io::Error::from(io::ErrorKind::NotFound))
        }
    }
    let clock = ManualClock::new(UtcNanos::from_unix_nanos(1_800_000_000_000_000_000));
    let shared: Arc<dyn Clock> = Arc::new(clock);
    let id = Ident::new("tap").unwrap();
    let (link, capture) =
        TapCapture::new(&id, &settings(1 << 20), Gone, File::default(), &shared).unwrap();
    let mut config = RemoteConfig::new(
        id,
        InstrumentKind::SerialTap,
        admitted(),
        SpawnSpec {
            launcher: PathBuf::from(LAUNCHER),
            work_dir: scratch("work"),
            args: Vec::new(),
            spawner_socket: None,
        },
        LinkSet::new().with(LINK_NAME, HostLink::Listen(Box::new(link))),
    );
    config.clock = Arc::clone(&shared);
    config
        .settings
        .insert("endpoint".to_owned(), "solar@9600-8N1".to_owned());
    let mut tap = DriverTap::new(
        RemoteInstrument::new(config).unwrap(),
        capture,
        "solar@9600-8N1",
        &shared,
    );
    tap.identify().unwrap();
    let end = Instant::now() + BOUND;
    let e = loop {
        if let Err(e) = tap.poll() {
            break e;
        }
        assert!(Instant::now() < end, "no error");
        std::thread::sleep(Duration::from_millis(30));
    };
    assert!(matches!(e, InstrumentError::Absent(_)), "{e:?}");
    assert_eq!(tap.driver_crashes(), 0);
}
