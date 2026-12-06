//! The LD2410C radar driver (#534, step 5) under the daemon's supervisor: the
//! real driver code in its own process behind `saw-driver-launch`, both
//! sandbox stages, `subscribe`, and a listen-only link the daemon reads. The
//! radar's behaviour tests through the driver, and the host loop on top of it
//! for the silent and noise withholding the in-process reader had. Every
//! byte here is synthetic.
#![cfg(target_os = "linux")]

use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use saw_driver_ld2410::sim::SIM_RADAR_FRAME;
use saw_driver_ld2410::{LINK_NAME, MANIFEST};
use sawbones_driver_host::{
    sha256_hex, Admission, AdmittedDriver, HostLink, Limits, LinkSet, RemoteConfig,
    RemoteInstrument, RemoteState, SpawnSpec, SubscribeSpec,
};
use sawbones_instrument::{
    Clock, HealthState, Instrument, InstrumentError, InstrumentKind, ListenLink, ManualClock,
};
use sawbones_mvp_host::config;
use sawbones_mvp_host::host::{Driver, Host, SlotState, Withheld};
use sawbones_mvp_host::readers::NoSettings;
use sawbones_reading::{Ident, Observation, UtcNanos};

const DRIVER: &str = env!("CARGO_BIN_EXE_ld2410-under-test");
const LAUNCHER: &str = env!("CARGO_BIN_EXE_saw-driver-launch");
const BOUND: Duration = Duration::from_secs(15);

const CHANNELS: [&str; 8] = [
    "presence",
    "moving",
    "stationary",
    "moving_distance",
    "stationary_distance",
    "detection_distance",
    "moving_energy",
    "stationary_energy",
];

/// The port, as the test controls it: bytes to deliver, and a failure to
/// report from the next read.
#[derive(Default)]
struct FeedState {
    chunks: VecDeque<Vec<u8>>,
    fail: Option<io::ErrorKind>,
}

#[derive(Clone, Default)]
struct Feed(Arc<Mutex<FeedState>>);

impl Feed {
    fn push(&self, bytes: &[u8]) {
        self.0.lock().unwrap().chunks.push_back(bytes.to_vec());
    }

    fn fail_with(&self, kind: Option<io::ErrorKind>) {
        self.0.lock().unwrap().fail = kind;
    }
}

impl ListenLink for Feed {
    fn read(&mut self, buf: &mut [u8], _timeout: Duration) -> io::Result<usize> {
        let mut s = self.0.lock().unwrap();
        if let Some(kind) = s.fail {
            return Err(io::Error::from(kind));
        }
        let Some(mut chunk) = s.chunks.pop_front() else {
            return Ok(0);
        };
        let n = chunk.len().min(buf.len());
        buf[..n].copy_from_slice(&chunk[..n]);
        if n < chunk.len() {
            s.chunks.push_front(chunk.split_off(n));
        }
        Ok(n)
    }
}

fn scratch(tag: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "saw-radar-{tag}-{}-{}",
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
            name: "ld2410.radar".into(),
            version: "0.1.0".into(),
            exe_path: PathBuf::from(DRIVER),
            exe_sha256: sha256_hex(&std::fs::read(DRIVER).unwrap()),
            manifest_path,
            manifest_sha256: sha256_hex(MANIFEST.as_bytes()),
        })
        .unwrap(),
    )
}

fn limits() -> Limits {
    Limits {
        startup_deadline: Duration::from_secs(10),
        request_deadline: Duration::from_secs(10),
        close_deadline: Duration::from_millis(500),
        restart_floor: Duration::from_millis(100),
        restart_cap: Duration::from_millis(400),
        ..Limits::default()
    }
}

/// A subscribed radar driver over `feed`. With `args` `["--sim"]` the
/// driver replays its own frame and ignores the link.
fn radar(feed: &Feed, args: &[&str], clock: Arc<dyn Clock>) -> RemoteInstrument {
    let work = scratch("work");
    let mut config = RemoteConfig::new(
        Ident::new("radar").unwrap(),
        InstrumentKind::SerialSensor,
        admitted(),
        SpawnSpec {
            launcher: PathBuf::from(LAUNCHER),
            work_dir: work,
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            spawner_socket: None,
        },
        LinkSet::new().with(LINK_NAME, HostLink::Listen(Box::new(feed.clone()))),
    );
    config.limits = limits();
    config.clock = clock;
    config.subscribe = Some(SubscribeSpec {
        channels: CHANNELS.iter().map(|c| Ident::new(c).unwrap()).collect(),
        max_rate_hz: 20,
    });
    config
        .settings
        .insert("endpoint".to_owned(), "radar@256000-8N1".to_owned());
    RemoteInstrument::new(config).unwrap()
}

fn manual() -> (ManualClock, Arc<dyn Clock>) {
    let clock = ManualClock::new(UtcNanos::from_unix_nanos(1_800_000_000_000_000_000));
    let shared: Arc<dyn Clock> = Arc::new(clock.clone());
    (clock, shared)
}

/// Polls until `done` says so, at the host's pace, or fails the test.
fn poll_until(
    inst: &mut RemoteInstrument,
    what: &str,
    mut done: impl FnMut(&Result<Vec<Observation>, InstrumentError>) -> bool,
) -> Result<Vec<Observation>, InstrumentError> {
    let end = Instant::now() + BOUND;
    loop {
        let r = inst.poll();
        if done(&r) {
            return r;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}: {r:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn value<'a>(obs: &'a [Observation], channel: &str) -> &'a str {
    obs.iter()
        .find(|o| o.source_id.as_str() == format!("radar/{channel}"))
        .unwrap_or_else(|| panic!("no {channel}"))
        .value
        .text()
}

fn bad_frame() -> Vec<u8> {
    let mut bad = SIM_RADAR_FRAME.to_vec();
    bad[17] = 0x00; // a wrong tail
    bad
}

#[test]
fn a_subscribed_radar_streams_the_frames_the_daemon_read() {
    let (clock, shared) = manual();
    let feed = Feed::default();
    let mut inst = radar(&feed, &[], shared);
    inst.identify().unwrap();
    assert_eq!(inst.state(), RemoteState::Serving);
    feed.push(&SIM_RADAR_FRAME);
    let obs = poll_until(
        &mut inst,
        "the frame",
        |r| matches!(r, Ok(o) if !o.is_empty()),
    )
    .unwrap();
    assert_eq!(obs.len(), 8, "one observation per channel");
    assert_eq!(value(&obs, "presence"), "1");
    assert_eq!(value(&obs, "moving"), "0");
    assert_eq!(value(&obs, "stationary"), "1");
    assert_eq!(value(&obs, "moving_distance"), "0.81");
    assert_eq!(value(&obs, "stationary_energy"), "59");
    // The time of receipt is the daemon's.
    assert!(obs.iter().all(|o| o.received_at == clock.now()));
    assert_eq!(inst.health().state, HealthState::Ok);
    let stats = inst.stats();
    assert_eq!((stats.crashes, stats.dropped_observations), (0, 0));
    assert_eq!(stats.refused_writes, 0);
}

#[test]
fn the_sim_mode_replays_a_frame_with_no_link_bytes() {
    let (_, shared) = manual();
    let feed = Feed::default();
    let mut inst = radar(&feed, &["--sim"], shared);
    inst.identify().unwrap();
    let obs = poll_until(
        &mut inst,
        "the sim frame",
        |r| matches!(r, Ok(o) if !o.is_empty()),
    )
    .unwrap();
    assert_eq!(obs.len(), 8);
    assert_eq!(value(&obs, "moving_distance"), "0.81");
}

/// #534 step 5: silence is a poll error of the line and not of the process,
/// and the driver is kept. Before any frame it is quiet and the module stays
/// `Absent`; after frames it is a timeout; and a frame ends it.
#[test]
fn regression_534_a_silent_radar_is_quiet_then_a_timeout_and_its_driver_is_kept() {
    let (_, shared) = manual();
    let feed = Feed::default();
    let mut inst = radar(&feed, &[], shared);
    inst.identify().unwrap();
    let pid = inst.pid().unwrap();
    for _ in 0..3 {
        assert_eq!(inst.poll().unwrap(), Vec::new(), "quiet, not an error");
    }
    assert_eq!(inst.health().state, HealthState::Absent);
    assert_eq!(inst.health().timeouts, 0);
    feed.push(&SIM_RADAR_FRAME);
    poll_until(
        &mut inst,
        "the frame",
        |r| matches!(r, Ok(o) if !o.is_empty()),
    )
    .unwrap();
    let e = poll_until(&mut inst, "a timeout", |r| r.is_err()).unwrap_err();
    assert!(matches!(e, InstrumentError::Timeout { .. }), "{e:?}");
    assert_eq!(inst.pid(), Some(pid), "the driver was not killed");
    assert_eq!(inst.stats().crashes, 0);
    assert_eq!(inst.state(), RemoteState::Serving);
    feed.push(&SIM_RADAR_FRAME);
    poll_until(
        &mut inst,
        "a frame after silence",
        |r| matches!(r, Ok(o) if !o.is_empty()),
    )
    .unwrap();
    assert_eq!(inst.pid(), Some(pid));
    assert_eq!(inst.health().consecutive_failures, 0);
}

/// #534 step 5: bytes that are not frames are malformed, and the driver is
/// kept, as it is for silence.
#[test]
fn regression_534_a_radar_sending_only_bad_frames_is_malformed_and_its_driver_is_kept() {
    let (_, shared) = manual();
    let feed = Feed::default();
    let mut inst = radar(&feed, &[], shared);
    inst.identify().unwrap();
    let pid = inst.pid().unwrap();
    feed.push(&bad_frame());
    let e = poll_until(&mut inst, "malformed", |r| r.is_err()).unwrap_err();
    assert!(matches!(e, InstrumentError::Malformed(_)), "{e:?}");
    assert_eq!(inst.pid(), Some(pid));
    assert_eq!(inst.stats().crashes, 0);
    assert!(inst.health().malformed >= 1);
}

#[test]
fn a_port_that_went_away_is_absent_and_any_other_read_failure_is_io() {
    let (_, shared) = manual();
    let feed = Feed::default();
    let mut inst = radar(&feed, &[], shared);
    inst.identify().unwrap();
    feed.fail_with(Some(io::ErrorKind::NotFound));
    let e = poll_until(&mut inst, "absent", |r| r.is_err()).unwrap_err();
    assert!(matches!(e, InstrumentError::Absent(_)), "{e:?}");
    feed.fail_with(Some(io::ErrorKind::BrokenPipe));
    let e = poll_until(&mut inst, "io", |r| r.is_err()).unwrap_err();
    assert!(matches!(e, InstrumentError::Io(_)), "{e:?}");
    feed.fail_with(None);
    assert_eq!(inst.stats().crashes, 0, "a line fault is not a crash");
}

/// The host loop on a driver-backed radar: withheld silent before any frame
/// and after the frames stop, withheld as noise for bytes that are not
/// frames, serving when a frame arrives, and through all of it the same
/// driver process is kept and never reopened (`Withheld::Silent` and
/// `Withheld::Noise`, as with the in-process reader).
#[test]
fn regression_534_the_host_withholds_a_driver_backed_radar_as_silent_or_noise_and_keeps_it() {
    let (clock, shared) = manual();
    let feed = Feed::default();
    let text = "[host]\npoll_ms = 50\nhistory = 4\n[[instrument]]\nid = \"radar\"\nkind = \"ld2410\"\nport = \"/dev/null\"\nmark_set = \"2026-12-08\"\n";
    let cfg = config::parse(text).unwrap();
    let opener_feed = feed.clone();
    let opener_clock = Arc::clone(&shared);
    let mut host = Host::new(cfg, Arc::clone(&shared), move |_| {
        let (feed, clock) = (opener_feed.clone(), Arc::clone(&opener_clock));
        Box::new(move || {
            // The host asks for the identity; this builds only the reader.
            Ok(Driver::Facts(Box::new(NoSettings(radar(
                &feed,
                &[],
                Arc::clone(&clock),
            )))))
        })
    });
    let mut step = |host: &mut Host| {
        clock.advance_nanos(60_000_000);
        host.tick();
        std::thread::sleep(Duration::from_millis(40));
    };
    let until = |host: &mut Host, step: &mut dyn FnMut(&mut Host), want: SlotState, what: &str| {
        let end = Instant::now() + BOUND;
        loop {
            step(host);
            let s = host.slot("radar").unwrap();
            if s.state() == want {
                return;
            }
            assert!(
                Instant::now() < end,
                "timed out waiting for {what}: {:?}",
                s.state()
            );
        }
    };
    until(
        &mut host,
        &mut step,
        SlotState::Withheld(Withheld::Silent),
        "silent before any frame",
    );
    feed.push(&bad_frame());
    until(
        &mut host,
        &mut step,
        SlotState::Withheld(Withheld::Noise),
        "noise",
    );
    feed.push(&SIM_RADAR_FRAME);
    until(&mut host, &mut step, SlotState::Serving, "serving");
    assert!(host
        .slot("radar")
        .unwrap()
        .channels()
        .contains_key("radar/presence"));
    until(
        &mut host,
        &mut step,
        SlotState::Withheld(Withheld::Silent),
        "silent after the frames stopped",
    );
    feed.push(&SIM_RADAR_FRAME);
    until(&mut host, &mut step, SlotState::Serving, "serving again");
    // One open for the whole run: nothing was dropped and reopened.
    assert_eq!(host.slot("radar").unwrap().opens(), 1);
}
