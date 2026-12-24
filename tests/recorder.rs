//! Recorder behaviour under device failures, driven by scripted fake devices.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use multirecorder::audio::{ActiveStream, InputSource, StreamEvent, StreamSink};
use multirecorder::export::{ExportFormat, export_session};
use multirecorder::recorder::{Recorder, RecorderConfig, TrackSpec, TrackState};
use multirecorder::session::{self, SessionMeta, SessionState};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Delivers audio in real time.
    Ok,
    /// Stream stays open but delivers nothing.
    Stalled,
    /// Device unplugged: running streams die, opening fails.
    Gone,
    /// Broken driver delivering audio far faster than real time.
    Flood,
    /// Glitching driver: a 20 ms gap of digital silence every 200 ms.
    Choppy,
    /// Driver holds audio back, then delivers all of it at once (nothing lost).
    Held,
}

#[derive(Clone)]
struct Control(Arc<Mutex<Mode>>);

impl Control {
    fn new(mode: Mode) -> Self {
        Self(Arc::new(Mutex::new(mode)))
    }
    fn set(&self, mode: Mode) {
        *self.0.lock().unwrap() = mode;
    }
    fn get(&self) -> Mode {
        *self.0.lock().unwrap()
    }
}

struct FakeSource {
    control: Control,
    sample_rate: u32,
    channels: u16,
    /// Constant sample value, so tests can tell audio from inserted silence.
    value: f32,
}

struct FakeStream {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for FakeStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl InputSource for FakeSource {
    fn open(&mut self, mut sink: StreamSink) -> Result<ActiveStream, String> {
        if self.control.get() == Mode::Gone {
            return Err("device not found".into());
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (control, rate, channels, value) = (
            self.control.clone(),
            self.sample_rate,
            self.channels,
            self.value,
        );
        let stop2 = stop.clone();
        let thread = thread::spawn(move || {
            let opened = Instant::now();
            let mut sent = 0u64;
            let mut last_tick = 0.0;
            while !stop2.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(5));
                let now = opened.elapsed().as_secs_f64();
                let tick = now - last_tick;
                last_tick = now;
                let due = (now * f64::from(rate)) as u64;
                match control.get() {
                    Mode::Ok => {
                        // A backlog (see `Held`) drains slowly, at twice real
                        // time, like a driver catching up bit by bit.
                        let allowance = (2.0 * tick * f64::from(rate)) as u64;
                        let frames = (due - sent).min(allowance.max(1));
                        sink.push(
                            &vec![value; frames as usize * usize::from(channels)],
                            usize::from(channels),
                        );
                        sent += frames;
                        continue;
                    }
                    Mode::Flood => {
                        let frames = 50 * (due - sent) as usize;
                        sink.push(
                            &vec![value; frames * usize::from(channels)],
                            usize::from(channels),
                        );
                    }
                    Mode::Choppy => {
                        let period = u64::from(rate) / 5;
                        let gap = u64::from(rate) / 50;
                        let frames: Vec<f32> = (sent..due)
                            .flat_map(|f| {
                                let s = if f % period < gap { 0.0 } else { value };
                                std::iter::repeat_n(s, usize::from(channels))
                            })
                            .collect();
                        sink.push(&frames, usize::from(channels));
                    }
                    Mode::Stalled => {}
                    Mode::Held => continue,
                    Mode::Gone => {
                        let _ = sink.events.send(StreamEvent {
                            fatal: true,
                            message: "device removed".into(),
                        });
                        return;
                    }
                }
                sent = due;
            }
        });
        Ok(Box::new(FakeStream {
            stop,
            thread: Some(thread),
        }))
    }
}

fn spec(name: &str, control: &Control, sample_rate: u32, channels: u16, value: f32) -> TrackSpec {
    TrackSpec {
        device_name: name.into(),
        device_id: format!("fake:{name}"),
        sample_rate,
        channels,
        loopback: false,
        source: Box::new(FakeSource {
            control: control.clone(),
            sample_rate,
            channels,
            value,
        }),
    }
}

fn test_config() -> RecorderConfig {
    RecorderConfig {
        buffer: Duration::from_secs(1),
        stall_timeout: Duration::from_millis(300),
        retry_interval: Duration::from_millis(100),
        flush_interval: Duration::from_millis(100),
        poll_interval: Duration::from_millis(5),
        idle_gap: Duration::from_millis(100),
        gap_threshold: Duration::from_millis(60),
        gap_confirm: Duration::from_millis(300),
        live_export: None,
    }
}

/// Reads a raw capture back as f32 samples.
fn read_raw(path: &std::path::Path) -> Vec<f32> {
    std::fs::read(path)
        .unwrap()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect()
}

/// Recorder tests run one at a time. Each starts several tracks whose threads
/// wake every few milliseconds; run in parallel on a 3-4 core CI machine they
/// starve each other, so tracks fall behind real time and timing checks fail.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    // A failed test poisons the lock; the others should still run.
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Seconds since the session started. Tests compare positions on the timeline
/// with these measured times rather than with sleep durations, because busy CI
/// machines can oversleep by hundreds of milliseconds.
fn at(rec: &Recorder) -> f64 {
    rec.elapsed().as_secs_f64()
}

fn seconds_of_silence(samples: &[f32], channels: u16, rate: u32) -> f64 {
    let frames = samples
        .chunks_exact(usize::from(channels))
        .filter(|f| f.iter().all(|&s| s == 0.0))
        .count();
    frames as f64 / f64::from(rate)
}

#[test]
fn mixed_formats_stay_aligned() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let ok = Control::new(Mode::Ok);
    let rec = Recorder::start(
        root.path(),
        vec![
            spec("A", &ok, 48_000, 2, 0.5),
            spec("B", &ok, 44_100, 1, 0.25),
            spec("C", &ok, 96_000, 6, 0.1),
        ],
        test_config(),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(800));
    let stopped = at(&rec);
    let started = rec.started_at();
    let (dir, meta) = rec.stop(Duration::from_secs(5)).unwrap();
    assert_eq!(meta.state, SessionState::Stopped);
    // The start time, to the millisecond, for lining up sessions by clock.
    let saved = session::parse_start(&meta.started_at).unwrap();
    assert!(
        (started - saved).num_milliseconds().abs() < 1,
        "{started} vs {saved}"
    );
    let log = std::fs::read_to_string(dir.join(session::LOG_FILE)).unwrap();
    let line = format!("start time: {}", session::format_start(&saved));
    assert!(log.contains(&line), "{line} not in {log}");

    let durations: Vec<f64> = meta
        .tracks
        .iter()
        .map(|t| {
            read_raw(&dir.join(&t.raw_file)).len() as f64
                / f64::from(t.channels)
                / f64::from(t.sample_rate)
        })
        .collect();
    for d in &durations {
        assert!(
            (d - durations[0]).abs() < 0.001,
            "durations differ: {durations:?}"
        );
        assert!(
            *d > stopped - 0.01 && *d < stopped + 0.3,
            "duration {d}, stopped at {stopped}"
        );
    }
}

#[test]
fn disconnect_and_reconnect_is_padded_with_silence() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let steady = Control::new(Mode::Ok);
    let flaky = Control::new(Mode::Ok);
    let rec = Recorder::start(
        root.path(),
        vec![
            spec("steady", &steady, 48_000, 2, 0.5),
            spec("flaky", &flaky, 48_000, 2, 0.5),
        ],
        test_config(),
    )
    .unwrap();

    thread::sleep(Duration::from_millis(400));
    let off = at(&rec);
    flaky.set(Mode::Gone);
    thread::sleep(Duration::from_millis(300));
    let statuses = rec.statuses();
    assert!(
        matches!(statuses[1].1.state, TrackState::Reconnecting(_)),
        "{:?}",
        statuses[1].1.state
    );
    assert_eq!(
        statuses[0].1.state,
        TrackState::Recording,
        "other devices keep recording"
    );
    thread::sleep(Duration::from_millis(300));
    let on = at(&rec);
    flaky.set(Mode::Ok);
    thread::sleep(Duration::from_millis(500));

    let statuses = rec.statuses();
    assert_eq!(statuses[1].1.state, TrackState::Recording);
    assert_eq!(statuses[1].1.reconnects, 1);
    let (dir, meta) = rec.stop(Duration::from_secs(5)).unwrap();

    let steady_raw = read_raw(&dir.join(&meta.tracks[0].raw_file));
    let flaky_raw = read_raw(&dir.join(&meta.tracks[1].raw_file));
    assert_eq!(
        steady_raw.len(),
        flaky_raw.len(),
        "tracks keep equal length"
    );
    let gap = seconds_of_silence(&flaky_raw, 2, 48_000);
    let away = on - off;
    assert!(
        gap > away - 0.2 && gap < away + 0.3,
        "device gone for {away:.2} s, gap {gap}"
    );
    assert!(seconds_of_silence(&steady_raw, 2, 48_000) < 0.1);
}

#[test]
fn stalled_device_is_detected_and_padded() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let ok = Control::new(Mode::Ok);
    let staller = Control::new(Mode::Ok);
    let rec = Recorder::start(
        root.path(),
        vec![
            spec("ok", &ok, 48_000, 1, 0.5),
            spec("staller", &staller, 48_000, 1, 0.5),
        ],
        test_config(),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(300));
    let off = at(&rec);
    staller.set(Mode::Stalled);
    thread::sleep(Duration::from_millis(1000));
    let on = at(&rec);
    staller.set(Mode::Ok);
    thread::sleep(Duration::from_millis(600));
    let statuses = rec.statuses();
    assert_eq!(statuses[1].1.state, TrackState::Recording);
    assert!(statuses[1].1.reconnects >= 1);
    let (dir, meta) = rec.stop(Duration::from_secs(5)).unwrap();

    let ok_raw = read_raw(&dir.join(&meta.tracks[0].raw_file));
    let stall_raw = read_raw(&dir.join(&meta.tracks[1].raw_file));
    assert_eq!(ok_raw.len(), stall_raw.len());
    let gap = seconds_of_silence(&stall_raw, 1, 48_000);
    let stalled = on - off;
    assert!(
        gap > stalled - 0.3 && gap < stalled + 0.4,
        "stalled for {stalled:.2} s, gap {gap}"
    );
}

/// Position (s) and length (s) of the first silence after audio started, in
/// a mono track (silence before the device connected is skipped).
fn silence_span(samples: &[f32], rate: u32) -> (f64, f64) {
    let audio = samples.iter().position(|&s| s != 0.0).unwrap_or(0);
    let start = audio
        + samples[audio..]
            .iter()
            .position(|&s| s == 0.0)
            .unwrap_or(samples.len() - audio);
    let len = samples[start..].iter().take_while(|&&s| s == 0.0).count();
    (start as f64 / f64::from(rate), len as f64 / f64::from(rate))
}

#[test]
fn short_delivery_gap_is_filled_and_reported() {
    // The device stops delivering for less than the stall timeout, so the
    // stream is kept; the audio after the gap must still land in its place.
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let ok = Control::new(Mode::Ok);
    let gappy = Control::new(Mode::Ok);
    let rec = Recorder::start(
        root.path(),
        vec![
            spec("ok", &ok, 48_000, 1, 0.5),
            spec("gappy", &gappy, 48_000, 1, 0.5),
        ],
        test_config(),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(400));
    let off = at(&rec);
    gappy.set(Mode::Stalled);
    thread::sleep(Duration::from_millis(180));
    let on = at(&rec);
    gappy.set(Mode::Ok);
    // The gap is confirmed `gap_confirm` after audio resumes.
    thread::sleep(Duration::from_millis(900));
    let statuses = rec.statuses();
    let st = &statuses[1].1;
    assert_eq!(st.state, TrackState::Recording);
    assert_eq!(st.reconnects, 0, "a short gap keeps the stream");
    assert_eq!((st.warnings.gaps, st.warnings.dropouts), (1, 1));
    let (dir, meta) = rec.stop(Duration::from_secs(5)).unwrap();

    let ok_raw = read_raw(&dir.join(&meta.tracks[0].raw_file));
    let gap_raw = read_raw(&dir.join(&meta.tracks[1].raw_file));
    assert_eq!(ok_raw.len(), gap_raw.len());
    assert_eq!(statuses[0].1.warnings.gaps, 0);
    let ok_gap = silence_span(&ok_raw, 48_000);
    assert!(ok_gap.1 < 0.01, "silence in steady track: {ok_gap:?}");
    let (start, len) = silence_span(&gap_raw, 48_000);
    let paused = on - off;
    assert!(
        len > paused - 0.06 && len < paused + 0.03,
        "paused {paused:.3} s, silence {len:.3} s"
    );
    assert!(
        start > off - 0.05 && start < off + 0.05,
        "paused at {off:.3} s, silence at {start:.3} s"
    );
    let log = std::fs::read_to_string(dir.join(session::LOG_FILE)).unwrap();
    assert!(log.contains("gappy): device sent no audio for"), "{log}");
    assert!(!log.contains("short gap of digital silence"), "{log}");
}

#[test]
fn late_burst_from_driver_is_not_a_gap() {
    // A driver that holds audio back and then delivers it all at once lost
    // nothing; inserting silence would push the track out of sync.
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let held = Control::new(Mode::Ok);
    let rec = Recorder::start(
        root.path(),
        vec![spec("held", &held, 48_000, 1, 0.5)],
        test_config(),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(400));
    held.set(Mode::Held);
    thread::sleep(Duration::from_millis(200));
    held.set(Mode::Ok);
    thread::sleep(Duration::from_millis(400));
    let st = rec.statuses()[0].1.clone();
    assert_eq!(st.warnings.gaps, 0);
    let (dir, meta) = rec.stop(Duration::from_secs(5)).unwrap();
    let raw = read_raw(&dir.join(&meta.tracks[0].raw_file));
    // Silence before the device connected doesn't count.
    let span = silence_span(&raw, 48_000);
    assert!(span.1 < 0.02, "silence inserted: {span:?}");
}

#[test]
fn missing_device_records_silence_without_blocking_others() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let ok = Control::new(Mode::Ok);
    let gone = Control::new(Mode::Gone);
    let rec = Recorder::start(
        root.path(),
        vec![
            spec("ok", &ok, 48_000, 2, 0.5),
            spec("gone", &gone, 48_000, 2, 0.5),
        ],
        test_config(),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(500));
    assert!(matches!(
        rec.statuses()[1].1.state,
        TrackState::Reconnecting(_)
    ));
    let (dir, meta) = rec.stop(Duration::from_secs(5)).unwrap();
    let ok_raw = read_raw(&dir.join(&meta.tracks[0].raw_file));
    let gone_raw = read_raw(&dir.join(&meta.tracks[1].raw_file));
    assert_eq!(ok_raw.len(), gone_raw.len());
    assert!(gone_raw.iter().all(|&s| s == 0.0));
}

#[test]
fn late_device_is_aligned_to_session_start() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let ok = Control::new(Mode::Ok);
    let late = Control::new(Mode::Gone);
    let rec = Recorder::start(
        root.path(),
        vec![
            spec("ok", &ok, 48_000, 1, 0.5),
            spec("late", &late, 48_000, 1, 0.5),
        ],
        test_config(),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(500));
    let on = at(&rec);
    late.set(Mode::Ok);
    thread::sleep(Duration::from_millis(500));
    let (dir, meta) = rec.stop(Duration::from_secs(5)).unwrap();
    let late_raw = read_raw(&dir.join(&meta.tracks[1].raw_file));
    // Leading silence covers the time before the device appeared, audio follows.
    let first_audio = late_raw.iter().position(|&s| s != 0.0).unwrap() as f64 / 48_000.0;
    assert!(
        first_audio > on - 0.1 && first_audio < on + 0.25,
        "device appeared at {on:.2} s, audio starts at {first_audio}"
    );
}

#[test]
fn data_on_disk_while_recording_is_recoverable() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let ok = Control::new(Mode::Ok);
    let rec = Recorder::start(
        root.path(),
        vec![spec("mic", &ok, 48_000, 2, 0.5)],
        test_config(),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(600));

    // Pretend the app just crashed: inspect the disk without stopping.
    let dir = rec.dir().to_path_buf();
    let found = session::find_unexported_sessions(root.path());
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].1.state, SessionState::Recording);
    let meta = SessionMeta::load(&dir).unwrap();
    let on_disk = std::fs::metadata(dir.join(&meta.tracks[0].raw_file))
        .unwrap()
        .len();
    let seconds = on_disk as f64 / (2.0 * 4.0 * 48_000.0);
    assert!(seconds > 0.3, "only {seconds} s flushed to disk");

    // A copy of the session as the crash left it exports fine.
    let copy = root.path().join("crashed");
    std::fs::create_dir(&copy).unwrap();
    for f in [session::META_FILE, &meta.tracks[0].raw_file] {
        std::fs::copy(dir.join(f), copy.join(f)).unwrap();
    }
    let outs = export_session(&copy, ExportFormat::Flac, &mut |_| {}).unwrap();
    assert!(std::fs::metadata(&outs[0]).unwrap().len() > 0);

    rec.stop(Duration::from_secs(5)).unwrap();
}

#[test]
fn runaway_device_cannot_fill_the_disk() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let ok = Control::new(Mode::Ok);
    let flood = Control::new(Mode::Flood);
    let config = test_config();
    let rec = Recorder::start(
        root.path(),
        vec![
            spec("ok", &ok, 48_000, 2, 0.5),
            spec("flood", &flood, 48_000, 2, 0.5),
        ],
        config.clone(),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(1500));
    let raw = rec.dir().join(&rec.statuses()[1].0.raw_file);
    let seconds_on_disk = std::fs::metadata(&raw).unwrap().len() as f64 / (2.0 * 4.0 * 48_000.0);
    let limit = rec.elapsed().as_secs_f64() + config.buffer.as_secs_f64() + 0.1;
    assert!(
        seconds_on_disk <= limit,
        "{seconds_on_disk} s on disk after {:?}",
        rec.elapsed()
    );
    let (dir, meta) = rec.stop(Duration::from_secs(5)).unwrap();
    let ok_len = std::fs::metadata(dir.join(&meta.tracks[0].raw_file))
        .unwrap()
        .len();
    let flood_len = std::fs::metadata(dir.join(&meta.tracks[1].raw_file))
        .unwrap()
        .len();
    assert_eq!(ok_len, flood_len);
}

#[test]
fn choppy_device_raises_warning_and_meters_move() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let ok = Control::new(Mode::Ok);
    let choppy = Control::new(Mode::Choppy);
    let rec = Recorder::start(
        root.path(),
        vec![
            spec("ok", &ok, 48_000, 2, 0.5),
            spec("choppy", &choppy, 48_000, 2, 0.5),
        ],
        test_config(),
    )
    .unwrap();
    // About 7 dropouts in 1.5 s; a busy CI machine may deliver them later.
    thread::sleep(Duration::from_millis(1500));
    let deadline = Instant::now() + Duration::from_secs(4);
    let statuses = loop {
        let statuses = rec.statuses();
        let w = &statuses[1].1.warnings;
        if (w.choppy && w.dropouts >= 4) || Instant::now() > deadline {
            break statuses;
        }
        thread::sleep(Duration::from_millis(50));
    };
    let (ok_st, choppy_st) = (&statuses[0].1, &statuses[1].1);
    assert!(!ok_st.warnings.any_problem(), "{:?}", ok_st.warnings);
    assert!(ok_st.levels.iter().all(|&l| l > 0.3), "{:?}", ok_st.levels);
    let seen = format!(
        "{:?} after {:.2} s, {:.2} s written",
        choppy_st.warnings,
        at(&rec),
        choppy_st.frames_written as f64 / 48_000.0
    );
    assert!(choppy_st.warnings.choppy, "{seen}");
    assert!(choppy_st.warnings.dropouts >= 4, "{seen}");
    let (dir, _) = rec.stop(Duration::from_secs(5)).unwrap();
    let log = std::fs::read_to_string(dir.join(session::LOG_FILE)).unwrap();
    assert!(log.contains("(choppy): WARNING choppy audio"), "{log}");
    // Individual dropouts are on record too, not only the choppy warning.
    let dropout_lines = |track: &str| {
        log.lines()
            .filter(|l| l.contains(track) && l.contains("dropout(s): short gap"))
            .count()
    };
    assert!(dropout_lines("(choppy)") >= 1, "{log}");
    assert_eq!(dropout_lines("(ok)"), 0, "{log}");
}

#[test]
fn monitor_checks_devices_without_recording() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let ok = Control::new(Mode::Ok);
    let choppy = Control::new(Mode::Choppy);
    let unplugged = Control::new(Mode::Ok);
    let rec = Recorder::monitor(
        root.path(),
        vec![
            spec("ok", &ok, 48_000, 2, 0.5),
            spec("choppy", &choppy, 48_000, 2, 0.5),
            spec("unplugged", &unplugged, 44_100, 1, 0.5),
        ],
        test_config(),
    )
    .unwrap();
    assert!(rec.is_monitor());
    thread::sleep(Duration::from_millis(400));
    unplugged.set(Mode::Gone);
    thread::sleep(Duration::from_millis(1100));

    let statuses = rec.statuses();
    assert!(!statuses[0].1.warnings.any_problem());
    assert!(statuses[0].1.levels.iter().all(|&l| l > 0.3));
    assert!(
        statuses[1].1.warnings.choppy,
        "{:?}",
        statuses[1].1.warnings
    );
    assert!(matches!(statuses[2].1.state, TrackState::Reconnecting(_)));
    let events = rec.take_events().join("\n");
    assert!(
        events.contains("monitoring started (not recording)"),
        "{events}"
    );
    assert!(
        events.contains("(choppy): WARNING choppy audio"),
        "{events}"
    );
    assert!(events.contains("(unplugged): lost device"), "{events}");
    assert!(rec.take_events().iter().all(|e| !e.contains("started")));

    let log_path = rec.stop_monitor(Duration::from_secs(5));
    let log = std::fs::read_to_string(&log_path).unwrap();
    assert!(log.contains("dropout(s)"), "{log}");
    assert!(log.contains("monitoring stopped after"), "{log}");
    // Nothing but the log was written: no session folder, no audio.
    let entries: Vec<_> = std::fs::read_dir(root.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(entries, vec![log_path.clone()]);
    let name = log_path.file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        name.starts_with("monitor-") && name.ends_with(".log"),
        "{name}"
    );
    assert!(session::find_unexported_sessions(root.path()).is_empty());
}

#[test]
fn quiet_loopback_is_padded_not_reconnected() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let ok = Control::new(Mode::Ok);
    // Windows loopback delivers no data at all while nothing is playing.
    let speakers = Control::new(Mode::Stalled);
    let mut loopback = spec("speakers", &speakers, 48_000, 2, 0.5);
    loopback.loopback = true;
    let rec = Recorder::start(
        root.path(),
        vec![spec("mic", &ok, 48_000, 2, 0.5), loopback],
        test_config(),
    )
    .unwrap();

    thread::sleep(Duration::from_millis(600));
    // Keeps up with the timeline while idle (minus idle_gap and poll jitter).
    // Polled: a busy CI machine may run the track thread late.
    let deadline = std::time::Instant::now() + Duration::from_millis(1500);
    let (st, checked) = loop {
        let checked = at(&rec);
        let st = rec.statuses()[1].1.clone();
        let kept_up = st.frames_written as f64 / 48_000.0 > checked - 0.2;
        if kept_up || std::time::Instant::now() > deadline {
            break (st, checked);
        }
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(st.state, TrackState::Recording);
    assert!(st.idle);
    assert!(
        st.frames_written as f64 / 48_000.0 > checked - 0.2,
        "{} frames at {checked:.2} s",
        st.frames_written
    );

    let playing = at(&rec);
    speakers.set(Mode::Ok);
    thread::sleep(Duration::from_millis(400));
    let paused = at(&rec);
    speakers.set(Mode::Stalled);
    thread::sleep(Duration::from_millis(500));
    let resumed_at = at(&rec);
    speakers.set(Mode::Ok);
    thread::sleep(Duration::from_millis(300));

    let st = rec.statuses()[1].1.clone();
    assert!(!st.idle);
    assert_eq!(
        st.reconnects, 0,
        "quiet periods must not trigger reconnects"
    );
    assert_eq!(st.warnings.dropouts, 0);
    let (dir, meta) = rec.stop(Duration::from_secs(5)).unwrap();

    let mic = read_raw(&dir.join(&meta.tracks[0].raw_file));
    let spk = read_raw(&dir.join(&meta.tracks[1].raw_file));
    assert_eq!(mic.len(), spk.len());
    // Audio lands where playback started and resumed on the shared timeline.
    let frames: Vec<bool> = spk.as_chunks::<2>().0.iter().map(|f| f[0] != 0.0).collect();
    // On failure, show where audio actually landed and what the track logged.
    let diag = format!(
        "\naudio segments (s): {:?}\nplaying {playing:.3}, paused {paused:.3}, resumed {resumed_at:.3}\n{}",
        segments(&frames, 48_000),
        std::fs::read_to_string(dir.join(session::LOG_FILE)).unwrap_or_default()
    );
    let first = frames.iter().position(|&a| a).unwrap() as f64 / 48_000.0;
    assert!(
        first > playing - 0.05 && first < playing + 0.2,
        "playback started at {playing:.2} s, audio starts at {first}{diag}"
    );
    // Search from the middle of the pause.
    let from = (paused + resumed_at) / 2.0;
    let resumed = frames[(from * 48_000.0) as usize..]
        .iter()
        .position(|&a| a)
        .unwrap() as f64
        / 48_000.0
        + from;
    assert!(
        resumed > resumed_at - 0.05 && resumed < resumed_at + 0.2,
        "playback resumed at {resumed_at:.2} s, audio resumes at {resumed}{diag}"
    );
}

/// Start and end times of runs of audio (non-silent frames).
fn segments(frames: &[bool], rate: u32) -> Vec<(f64, f64)> {
    let secs = |i: usize| (i as f64 / f64::from(rate) * 1000.0).round() / 1000.0;
    let mut out = Vec::new();
    let mut start = None;
    for (i, &a) in frames.iter().chain([&false]).enumerate() {
        match (a, start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                out.push((secs(s), secs(i)));
                start = None;
            }
            _ => {}
        }
    }
    out
}

fn live_config(format: ExportFormat) -> RecorderConfig {
    RecorderConfig {
        live_export: Some(format),
        ..test_config()
    }
}

#[test]
fn live_export_runs_during_recording_and_matches_timeline() {
    let _serial = serial();
    for format in [ExportFormat::Wav, ExportFormat::Flac] {
        let root = tempfile::tempdir().unwrap();
        let ok = Control::new(Mode::Ok);
        let flaky = Control::new(Mode::Ok);
        let rec = Recorder::start(
            root.path(),
            vec![
                spec("a", &ok, 48_000, 2, 0.5),
                spec("b", &flaky, 44_100, 1, 0.25),
            ],
            live_config(format),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(500));
        flaky.set(Mode::Gone);
        thread::sleep(Duration::from_millis(400));
        flaky.set(Mode::Ok);
        thread::sleep(Duration::from_millis(600));

        // Export is already under way while recording, and every stage's load
        // is measured. No upper bounds: load is wall-clock busy time, which on a
        // starved CI machine includes time the thread was preempted (seen: 0.94).
        for (_, st) in rec.statuses() {
            assert!(st.exported_frames > 0, "{format:?} {st:?}");
            let l = st.load;
            assert!(
                l.callback > 0.0 && l.writer > 0.0 && l.export > 0.0,
                "{l:?}"
            );
        }

        let mut last = -1.0f32;
        let (dir, meta) = rec
            .stop_with_progress(Duration::from_secs(5), &mut |p| {
                assert!(p >= last && p <= 1.0);
                last = p;
            })
            .unwrap();
        assert_eq!(last, 1.0);
        for t in &meta.tracks {
            assert!(
                !dir.join(&t.raw_file).exists(),
                "raw removed after live export"
            );
        }
        let outs = export_session(&dir, format, &mut |_| {}).unwrap();
        assert_eq!(outs.len(), 2);
        assert_eq!(
            SessionMeta::load(&dir).unwrap().state,
            SessionState::Exported
        );

        // Equal duration on the shared timeline despite different rates and a gap.
        let secs: Vec<f64> = outs
            .iter()
            .map(|p| match format {
                ExportFormat::Wav => {
                    let r = hound::WavReader::open(p).unwrap();
                    f64::from(r.duration()) / f64::from(r.spec().sample_rate)
                }
                ExportFormat::Flac => {
                    let r = claxon::FlacReader::open(p).unwrap();
                    let i = r.streaminfo();
                    i.samples.unwrap() as f64 / f64::from(i.sample_rate)
                }
            })
            .collect();
        assert!((secs[0] - secs[1]).abs() < 0.001, "{format:?} {secs:?}");
        assert!(secs[0] > 1.3, "{secs:?}");
    }
}

#[test]
fn failed_live_export_falls_back_to_raw_capture() {
    let _serial = serial();
    // FLAC can't hold 10 channels, so the live export fails immediately.
    let root = tempfile::tempdir().unwrap();
    let ok = Control::new(Mode::Ok);
    let rec = Recorder::start(
        root.path(),
        vec![spec("wide", &ok, 48_000, 10, 0.5)],
        live_config(ExportFormat::Flac),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(400));
    let (dir, meta) = rec.stop(Duration::from_secs(5)).unwrap();
    assert!(dir.join(&meta.tracks[0].raw_file).exists(), "raw kept");
    assert_eq!(meta.state, SessionState::Stopped);
    let log = std::fs::read_to_string(dir.join(session::LOG_FILE)).unwrap();
    assert!(log.contains("exporting from the raw capture"), "{log}");
    // The recording itself is unaffected and exports normally to WAV.
    let outs = export_session(&dir, ExportFormat::Wav, &mut |_| {}).unwrap();
    assert_eq!(
        hound::WavReader::open(&outs[0]).unwrap().spec().channels,
        10
    );
}

#[test]
fn repeated_nonfatal_events_are_throttled_and_version_is_logged() {
    struct FloodEvents;
    impl InputSource for FloodEvents {
        fn open(&mut self, sink: StreamSink) -> Result<ActiveStream, String> {
            for _ in 0..200 {
                let _ = sink.events.send(StreamEvent {
                    fatal: false,
                    message: "A buffer underrun or overrun occurred.".into(),
                });
            }
            let stop = Arc::new(AtomicBool::new(false));
            let stop2 = stop.clone();
            let thread = thread::spawn(move || {
                let mut sink = sink;
                while !stop2.load(Ordering::Relaxed) {
                    sink.push(&[0.25f32; 480], 1);
                    thread::sleep(Duration::from_millis(10));
                }
            });
            Ok(Box::new(FakeStream {
                stop,
                thread: Some(thread),
            }))
        }
    }

    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let rec = Recorder::start(
        root.path(),
        vec![TrackSpec {
            device_name: "cable".into(),
            device_id: "fake:cable".into(),
            sample_rate: 48_000,
            channels: 1,
            loopback: false,
            source: Box::new(FloodEvents),
        }],
        test_config(),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(250));
    let (dir, meta) = rec.stop(Duration::from_secs(5)).unwrap();

    assert_eq!(meta.app_version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
    let log = std::fs::read_to_string(dir.join(session::LOG_FILE)).unwrap();
    assert!(
        log.contains(&format!("multirecorder {}", env!("CARGO_PKG_VERSION"))),
        "{log}"
    );
    let underrun_lines: Vec<&str> = log.lines().filter(|l| l.contains("underrun")).collect();
    assert!(
        underrun_lines.len() <= 5,
        "expected throttled underrun lines, got {}: {log}",
        underrun_lines.len()
    );
    assert!(
        log.contains("repeated 199 more time(s)"),
        "expected summary repeat count in log: {log}"
    );
}
