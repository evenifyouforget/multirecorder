//! Multi-device recorder.
//!
//! Every track runs on its own thread and owns its device stream and raw
//! capture file, so a failing device or a slow write only affects that track.
//!
//! All tracks share one timeline that starts when recording starts. Whenever a
//! track has no audio (device missing, stalled, ring buffer overflow) it is
//! padded with silence, so tracks stay aligned and have equal length at the end.
//!
//! In monitor mode the same track threads run with the same checks, but no
//! audio is written and no session folder is created; only an event log is.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::analysis::{Analyzer, LevelHistory, Warnings};
use crate::audio::{ActiveStream, InputSource, StreamEvent, StreamSink};
use crate::export::{ExportFormat, LiveExport, LiveExportControl};
use crate::session::{self, SessionLog, SessionMeta, SessionState, TrackMeta};

#[derive(Clone, Debug)]
pub struct RecorderConfig {
    /// Ring buffer length between audio callback and writer; absorbs disk lag.
    pub buffer: Duration,
    /// A stream that delivers no audio for this long is considered stalled and rebuilt.
    pub stall_timeout: Duration,
    /// Delay between attempts to reopen a missing device.
    pub retry_interval: Duration,
    /// How often captured audio is flushed to disk (bounds data lost in a crash).
    pub flush_interval: Duration,
    /// Writer loop period.
    pub poll_interval: Duration,
    /// Loopback sources send nothing while nothing plays; after this long
    /// without data their track is filled with silence up to real time.
    pub idle_gap: Duration,
    /// A running stream that delivers nothing for at least this long (but
    /// less than `stall_timeout`) has a gap: it is logged and filled with
    /// silence, so later audio stays in sync.
    pub gap_threshold: Duration,
    /// A possible gap is only filled once the audio after it has stopped
    /// catching up for this long. Drivers sometimes deliver held-back audio
    /// slowly, or pause briefly while doing so; filling too early would push
    /// the track ahead. Waiting longer only delays the decision.
    pub gap_confirm: Duration,
    /// Export to this format alongside the recording, so stopping is quick.
    pub live_export: Option<ExportFormat>,
}

impl Default for RecorderConfig {
    fn default() -> Self {
        Self {
            buffer: Duration::from_secs(4),
            stall_timeout: Duration::from_secs(2),
            retry_interval: Duration::from_secs(2),
            flush_interval: Duration::from_secs(1),
            poll_interval: Duration::from_millis(15),
            idle_gap: Duration::from_millis(100),
            gap_threshold: Duration::from_millis(100),
            gap_confirm: Duration::from_millis(500),
            live_export: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackState {
    Starting,
    Recording,
    /// Device unavailable; padding silence and retrying. Holds the last error.
    Reconnecting(String),
    Stopped,
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct TrackStatus {
    pub state: TrackState,
    pub frames_written: u64,
    /// Frames of silence inserted for gaps (device missing, stalls, overflows).
    pub silence_frames: u64,
    pub reconnects: u32,
    /// Loopback source currently delivering nothing (nothing is playing).
    pub idle: bool,
    /// Frames already exported during recording (live export only).
    pub exported_frames: u64,
    pub load: Load,
    /// Per-channel meter level (linear peak with decay), for display.
    pub levels: Vec<f32>,
    /// Peak of all channels per slice over the last minute, oldest first.
    pub history: Vec<f32>,
    pub warnings: Warnings,
}

/// Share of one CPU core each stage of a track uses, as a fraction of real
/// time (1.0 = busy all the time, i.e. barely keeping up).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Load {
    /// Our code inside the real-time audio callback (hard deadline).
    pub callback: f32,
    /// Writer thread: draining, analysis and disk writes (4 s of slack).
    pub writer: f32,
    /// Live export encoding (only delays Stop if it falls behind).
    pub export: f32,
}

impl Load {
    /// The most loaded stage.
    pub fn max(&self) -> f32 {
        self.callback.max(self.writer).max(self.export)
    }
}

/// A device to record, with the format fixed at session start.
pub struct TrackSpec {
    pub device_name: String,
    pub device_id: String,
    pub sample_rate: u32,
    pub channels: u16,
    /// Output device recorded via loopback: silence is delivered as no data.
    pub loopback: bool,
    pub source: Box<dyn InputSource>,
}

struct Track {
    meta: TrackMeta,
    status: Arc<Mutex<TrackStatus>>,
    thread: Option<JoinHandle<()>>,
    export: Option<LiveExport>,
}

pub struct Recorder {
    /// Session folder, or the output folder holding the log when monitoring.
    dir: PathBuf,
    /// None when monitoring.
    meta: Option<SessionMeta>,
    log_path: PathBuf,
    start: Instant,
    /// Wall-clock time of `start`.
    started: chrono::DateTime<chrono::Local>,
    stop_at: Arc<OnceLock<Instant>>,
    tracks: Vec<Track>,
    log: Arc<SessionLog>,
}

impl Recorder {
    /// Creates a session directory under `root` and starts recording every track.
    pub fn start(root: &Path, specs: Vec<TrackSpec>, config: RecorderConfig) -> Result<Self> {
        anyhow::ensure!(!specs.is_empty(), "no devices selected");
        let dir = session::create_session_dir(root)?;
        let log_path = dir.join(session::LOG_FILE);
        let log = Arc::new(SessionLog::open_file(&log_path));

        let metas = track_metas(&specs, |i, s| session::raw_file_name(i, &s.device_name));
        let mut meta = SessionMeta::new(metas.clone());

        let files = metas
            .iter()
            .map(|m| {
                let path = dir.join(&m.raw_file);
                File::create(&path)
                    .map(Some)
                    .with_context(|| format!("creating {}", path.display()))
            })
            .collect::<Result<Vec<_>>>()?;
        session::sync_dir(&dir);

        // Position 0 of every track is this moment. Wall clock and timeline
        // are read together so the logged start time matches the audio.
        let start = Instant::now();
        let started = chrono::Local::now();
        meta.started_at = started.to_rfc3339_opts(chrono::SecondsFormat::Millis, false);
        meta.save(&dir)?;
        log.line(&format!("recording started in {}", dir.display()));
        log.line(&session::app_and_os_info());
        log.line(&format!(
            "start time: {} = 0:00 in every track (this computer's clock)",
            session::format_start(&started)
        ));
        let mut rec = Self {
            dir,
            meta: Some(meta),
            log_path,
            start,
            started,
            stop_at: Arc::new(OnceLock::new()),
            tracks: Vec::new(),
            log,
        };
        rec.spawn_tracks(specs, metas, files, &config)?;
        Ok(rec)
    }

    /// Watches every track like a recording would (meters, warnings, gaps,
    /// reconnects) without writing any audio. Events go to
    /// `<root>/monitor-YYYYMMDD-HHMMSS.log`; if that can't be written,
    /// monitoring still runs.
    pub fn monitor(root: &Path, specs: Vec<TrackSpec>, config: RecorderConfig) -> Result<Self> {
        anyhow::ensure!(!specs.is_empty(), "no devices selected");
        if let Err(e) = std::fs::create_dir_all(root) {
            log::warn!("cannot create {}: {e}", root.display());
        }
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let log_path = root.join(format!("monitor-{stamp}.log"));
        let log = Arc::new(SessionLog::open_file(&log_path));
        let metas = track_metas(&specs, |_, _| String::new());
        let files = metas.iter().map(|_| None).collect();
        log.line("monitoring started (not recording)");
        log.line(&session::app_and_os_info());
        let mut rec = Self {
            dir: root.to_path_buf(),
            meta: None,
            log_path,
            start: Instant::now(),
            started: chrono::Local::now(),
            stop_at: Arc::new(OnceLock::new()),
            tracks: Vec::new(),
            log,
        };
        let config = RecorderConfig {
            live_export: None,
            ..config
        };
        rec.spawn_tracks(specs, metas, files, &config)?;
        Ok(rec)
    }

    fn spawn_tracks(
        &mut self,
        specs: Vec<TrackSpec>,
        metas: Vec<TrackMeta>,
        files: Vec<Option<File>>,
        config: &RecorderConfig,
    ) -> Result<()> {
        let log = &self.log;
        for (i, ((spec, meta), file)) in specs.into_iter().zip(metas).zip(files).enumerate() {
            log.line(&format!(
                "track {}: {} ({} ch, {} Hz)",
                i + 1,
                meta.device_name,
                meta.channels,
                meta.sample_rate
            ));
            let status = Arc::new(Mutex::new(TrackStatus {
                state: TrackState::Starting,
                frames_written: 0,
                silence_frames: 0,
                reconnects: 0,
                idle: false,
                exported_frames: 0,
                load: Load::default(),
                levels: vec![0.0; usize::from(meta.channels)],
                history: Vec::new(),
                warnings: Warnings::default(),
            }));
            // Export runs beside the recording; if it can't start, the track is
            // simply exported after Stop instead.
            let export = config.live_export.and_then(|format| {
                LiveExport::spawn(&self.dir, &meta, format)
                    .inspect_err(|e| log.line(&format!("live export unavailable: {e:#}")))
                    .ok()
            });
            let worker = TrackWorker {
                name: format!("track {} ({})", i + 1, meta.device_name),
                source: spec.source,
                writer: RawWriter::new(file, meta.channels),
                sample_rate: meta.sample_rate,
                channels: meta.channels,
                loopback: meta.loopback,
                start: self.start,
                stop_at: self.stop_at.clone(),
                status: status.clone(),
                log: log.clone(),
                config: config.clone(),
                export: export.as_ref().map(|e| e.control.clone()),
            };
            let thread = thread::Builder::new()
                .name(format!("track-{}", i + 1))
                .spawn(move || worker.run_guarded())
                .context("spawning track thread")?;
            self.tracks.push(Track {
                meta,
                status,
                thread: Some(thread),
                export,
            });
        }
        Ok(())
    }

    pub fn is_monitor(&self) -> bool {
        self.meta.is_none()
    }

    /// The session's `session.log`, or the monitor log.
    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    /// Log lines written since the previous call, for display.
    pub fn take_events(&self) -> Vec<String> {
        self.log.take_new()
    }

    /// When the shared timeline started (0:00 in every track), by this
    /// computer's clock.
    pub fn started_at(&self) -> chrono::DateTime<chrono::Local> {
        self.started
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn elapsed(&self) -> Duration {
        self.stop_at
            .get()
            .map_or_else(|| self.start.elapsed(), |t| *t - self.start)
    }

    pub fn statuses(&self) -> Vec<(TrackMeta, TrackStatus)> {
        self.tracks
            .iter()
            .map(|t| {
                (
                    t.meta.clone(),
                    t.status.lock().expect("status lock").clone(),
                )
            })
            .collect()
    }

    /// Stops all tracks and marks the session as stopped.
    ///
    /// A track thread stuck inside a driver call is abandoned after `timeout`;
    /// its raw file is still valid and gets exported with whatever it holds.
    pub fn stop(self, timeout: Duration) -> Result<(PathBuf, SessionMeta)> {
        self.stop_with_progress(timeout, &mut |_| {})
    }

    /// Like [`Recorder::stop`], then waits for live exports to finish the last
    /// few seconds. `progress` receives 0..=1 for that wait. Tracks whose live
    /// export failed keep their raw capture for [`crate::export::export_session`].
    pub fn stop_with_progress(
        mut self,
        timeout: Duration,
        progress: &mut dyn FnMut(f32),
    ) -> Result<(PathBuf, SessionMeta)> {
        self.stop_tracks(timeout);
        self.finish_exports(progress);
        let mut meta = self.meta.take().context("monitoring, not recording")?;
        meta.state = SessionState::Stopped;
        meta.save(&self.dir)?;
        self.log.line(&format!(
            "recording stopped after {:.1} s",
            self.elapsed().as_secs_f64()
        ));
        Ok((self.dir.clone(), meta))
    }

    /// Stops monitoring; returns the monitor log's path.
    pub fn stop_monitor(mut self, timeout: Duration) -> PathBuf {
        self.stop_tracks(timeout);
        self.log.line(&format!(
            "monitoring stopped after {:.1} s",
            self.elapsed().as_secs_f64()
        ));
        self.log_path.clone()
    }

    /// Signals every track to stop and waits for them; a track thread stuck
    /// inside a driver call is abandoned after `timeout`.
    fn stop_tracks(&mut self, timeout: Duration) {
        let _ = self.stop_at.set(Instant::now());
        let deadline = Instant::now() + timeout;
        for track in &mut self.tracks {
            let Some(handle) = track.thread.take() else {
                continue;
            };
            while !handle.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                self.log.line(&format!(
                    "{} did not stop in time; abandoning it",
                    track.meta.device_name
                ));
                if let Some(e) = &track.export {
                    e.control.cancel.store(true, Ordering::Relaxed);
                }
            }
        }
    }
}

fn track_metas(
    specs: &[TrackSpec],
    raw_file: impl Fn(usize, &TrackSpec) -> String,
) -> Vec<TrackMeta> {
    specs
        .iter()
        .enumerate()
        .map(|(i, s)| TrackMeta {
            raw_file: raw_file(i, s),
            device_name: s.device_name.clone(),
            device_id: s.device_id.clone(),
            sample_rate: s.sample_rate,
            channels: s.channels,
            loopback: s.loopback,
        })
        .collect()
}

impl Recorder {
    fn finish_exports(&mut self, progress: &mut dyn FnMut(f32)) {
        let exports: Vec<(String, LiveExport)> = self
            .tracks
            .iter_mut()
            .filter_map(|t| Some((t.meta.device_name.clone(), t.export.take()?)))
            .collect();
        let total: u64 = exports
            .iter()
            .map(|(_, e)| e.control.final_frames.get().copied().unwrap_or(0))
            .sum::<u64>()
            .max(1);
        while !exports.iter().all(|(_, e)| e.is_finished()) {
            let done: u64 = exports
                .iter()
                .map(|(_, e)| e.control.done_frames.load(Ordering::Relaxed))
                .sum();
            progress(done as f32 / total as f32);
            thread::sleep(Duration::from_millis(50));
        }
        for (name, export) in exports {
            match export.join() {
                Ok(path) => self.log.line(&format!("exported {}", path.display())),
                Err(e) => self.log.line(&format!(
                    "{name}: live export did not complete ({e:#}); exporting from the raw capture"
                )),
            }
        }
        progress(1.0);
    }
}

/// Buffered writer for a raw capture file that tracks its length in frames.
/// Without a file (monitor mode) it only counts, so the timeline logic is
/// identical with and without recording.
struct RawWriter {
    file: Option<BufWriter<File>>,
    channels: usize,
    samples: u64,
    scratch: Vec<u8>,
}

impl RawWriter {
    fn new(file: Option<File>, channels: u16) -> Self {
        Self {
            file: file.map(|f| BufWriter::with_capacity(256 * 1024, f)),
            channels: usize::from(channels),
            samples: 0,
            scratch: Vec::new(),
        }
    }

    /// Whole frames written. Samples may arrive split mid-frame across calls.
    fn frames(&self) -> u64 {
        self.samples / self.channels as u64
    }

    fn write_samples(&mut self, samples: &[f32]) -> std::io::Result<()> {
        if let Some(file) = &mut self.file {
            self.scratch.clear();
            self.scratch
                .extend(samples.iter().flat_map(|s| s.to_le_bytes()));
            file.write_all(&self.scratch)?;
        }
        self.samples += samples.len() as u64;
        Ok(())
    }

    fn write_silence(&mut self, frames: u64) -> std::io::Result<()> {
        static CHUNK: [u8; 64 * 1024] = [0; 64 * 1024];
        if let Some(file) = &mut self.file {
            let mut bytes = frames * self.channels as u64 * 4;
            while bytes > 0 {
                let n = bytes.min(CHUNK.len() as u64) as usize;
                file.write_all(&CHUNK[..n])?;
                bytes -= n as u64;
            }
        }
        self.samples += frames * self.channels as u64;
        Ok(())
    }

    /// Pads with silence up to `frames`; returns how many frames were added.
    fn pad_to(&mut self, frames: u64) -> std::io::Result<u64> {
        let missing = frames.saturating_sub(self.frames());
        if missing > 0 {
            self.write_silence(missing)?;
        }
        Ok(missing)
    }

    fn truncate_to(&mut self, frames: u64) -> std::io::Result<()> {
        if self.frames() > frames {
            if let Some(file) = &mut self.file {
                file.flush()?;
                file.get_ref().set_len(frames * self.channels as u64 * 4)?;
            }
            self.samples = frames * self.channels as u64;
        }
        Ok(())
    }

    fn sync(&mut self) -> std::io::Result<()> {
        match &mut self.file {
            Some(file) => {
                file.flush()?;
                file.get_ref().sync_data()
            }
            None => Ok(()),
        }
    }
}

/// Delivery gaps filled since the last log line.
#[derive(Default)]
struct GapLog {
    count: u64,
    frames: u64,
    /// All gap frames filled so far (part of the track's inserted silence).
    total_frames: u64,
}

/// Rate-limits repeated identical non-fatal stream events (e.g. a virtual
/// cable firing WASAPI discontinuity notifications dozens of times a second)
/// so logs stay small and readable while keeping the exact repeat count.
struct EventThrottle {
    interval: Duration,
    last_msg: String,
    suppressed: u64,
    last_logged: Option<Instant>,
}

impl EventThrottle {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_msg: String::new(),
            suppressed: 0,
            last_logged: None,
        }
    }

    fn record(&mut self, now: Instant, msg: &str, name: &str, log: &SessionLog) {
        if self
            .last_logged
            .is_some_and(|t| now.duration_since(t) < self.interval)
            && msg == self.last_msg
        {
            self.suppressed += 1;
            return;
        }
        self.flush(name, log);
        log.line(&format!("{name}: {msg}"));
        self.last_msg.clear();
        self.last_msg.push_str(msg);
        self.last_logged = Some(now);
    }

    fn maybe_flush(&mut self, now: Instant, name: &str, log: &SessionLog) {
        if self.suppressed > 0
            && self
                .last_logged
                .is_some_and(|t| now.duration_since(t) >= self.interval)
        {
            self.flush(name, log);
            self.last_logged = Some(now);
        }
    }

    fn flush(&mut self, name: &str, log: &SessionLog) {
        if self.suppressed > 0 {
            log.line(&format!(
                "{name}: {} (repeated {} more time(s))",
                self.last_msg, self.suppressed
            ));
            self.suppressed = 0;
        }
    }
}

enum GapCheck {
    /// No gap: write the audio.
    Drain,
    /// Possible gap: keep the audio in the ring a little longer.
    Hold,
    /// Gap confirmed: insert this many frames of silence, then the audio.
    Fill(u64),
}

/// Notices when a running stream delivered nothing for a moment, and how
/// much silence puts the audio after it back in its place on the timeline.
///
/// The lag (timeline position minus frames received) stays steady while a
/// device delivers in real time; it only wobbles by a buffer period or so.
/// A pause in delivery shows up as a jump in lag by the pause's length when
/// audio arrives again. Drivers often deliver delayed audio late, quickly or
/// slowly; while they catch up the jump keeps shrinking. So a jump only
/// counts once it has stopped shrinking for `confirm` (or after `max_hold`,
/// half the ring buffer). The baseline follows slow clock drift: it
/// rises with the lag at once and sinks slowly, which also forgets startup
/// latency.
struct GapDetector {
    threshold: f64,
    confirm: Duration,
    max_hold: Duration,
    /// How much the jump must shrink to count as catching up (jitter margin).
    tolerance: f64,
    /// Frames per second the baseline may sink.
    sink_rate: f64,
    base: Option<f64>,
    last: Instant,
    suspect: Option<Suspect>,
}

/// A jump in lag being watched.
struct Suspect {
    first: Instant,
    /// When the jump last shrank, and to what.
    shrank: Instant,
    smallest: f64,
}

impl GapDetector {
    fn new(threshold: Duration, confirm: Duration, max_hold: Duration, sample_rate: u32) -> Self {
        let rate = f64::from(sample_rate);
        Self {
            threshold: threshold.as_secs_f64() * rate,
            confirm,
            max_hold: max_hold.max(confirm),
            tolerance: threshold.as_secs_f64() * rate / 2.0,
            sink_rate: 0.01 * rate,
            base: None,
            last: Instant::now(),
            suspect: None,
        }
    }

    /// For a new stream, whose latency may differ.
    fn reset(&mut self) {
        self.base = None;
        self.suspect = None;
    }

    /// `lag` is measured when audio is waiting to be written. `force` decides
    /// without waiting (the stream has ended, so no catch-up can follow).
    fn check(&mut self, now: Instant, lag: i64, force: bool) -> GapCheck {
        let lag = lag as f64;
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        let Some(base) = self.base else {
            self.base = Some(lag);
            return GapCheck::Drain;
        };
        let base = base - self.sink_rate * elapsed;
        self.base = Some(base);
        let excess = lag - base;
        if excess < self.threshold {
            self.suspect = None;
            self.base = Some(base.max(lag));
            return GapCheck::Drain;
        }
        let s = self.suspect.get_or_insert(Suspect {
            first: now,
            shrank: now,
            smallest: excess,
        });
        if excess < s.smallest - self.tolerance {
            s.smallest = excess;
            s.shrank = now;
        }
        if force
            || now.duration_since(s.shrank) >= self.confirm
            || now.duration_since(s.first) >= self.max_hold
        {
            self.suspect = None;
            GapCheck::Fill(excess.round() as u64)
        } else {
            GapCheck::Hold
        }
    }
}

struct OpenStream {
    _stream: ActiveStream,
    consumer: rtrb::Consumer<f32>,
    events: Receiver<StreamEvent>,
    last_data: Instant,
}

struct TrackWorker {
    name: String,
    source: Box<dyn InputSource>,
    writer: RawWriter,
    sample_rate: u32,
    channels: u16,
    loopback: bool,
    start: Instant,
    stop_at: Arc<OnceLock<Instant>>,
    status: Arc<Mutex<TrackStatus>>,
    log: Arc<SessionLog>,
    config: RecorderConfig,
    export: Option<Arc<LiveExportControl>>,
}

impl TrackWorker {
    fn run_guarded(mut self) {
        let status = self.status.clone();
        let log = self.log.clone();
        let name = self.name.clone();
        let export = self.export.clone();
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| self.run()));
        let failure = match result {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(format!("disk write failed: {e}")),
            Err(_) => Some("internal error (panic)".to_string()),
        };
        if let Some(msg) = failure {
            if let Some(e) = &export {
                e.cancel.store(true, Ordering::Relaxed);
            }
            log.line(&format!("{name}: stopped recording: {msg}"));
            if let Ok(mut s) = status.lock() {
                s.state = TrackState::Failed(msg);
            }
        }
    }

    /// Frames that should exist on the shared timeline at `t`.
    fn timeline_frames(&self, t: Instant) -> u64 {
        (t.saturating_duration_since(self.start).as_secs_f64() * f64::from(self.sample_rate))
            .round() as u64
    }

    fn log_warning_changes(&self, old: &Warnings, new: &Warnings) {
        if new.choppy && !old.choppy {
            self.log.line(&format!(
                "{}: WARNING choppy audio (repeated dropouts; {} so far)",
                self.name, new.dropouts
            ));
        }
        if new.no_signal != old.no_signal {
            let what = if new.no_signal {
                "no signal"
            } else {
                "signal back"
            };
            self.log.line(&format!("{}: {what}", self.name));
        }
    }

    /// Logs dropouts and clipping since the last report, at most once a
    /// second, so a single short cutout is on record without flooding the log.
    fn log_new_events(&self, reported: &mut Warnings, now: &Warnings, gaps: &mut GapLog) {
        if gaps.count > 0 {
            let ms = gaps.frames * 1000 / u64::from(self.sample_rate);
            let what = if gaps.count == 1 {
                format!("device sent no audio for {ms} ms")
            } else {
                format!(
                    "device sent no audio {} times, {ms} ms in total",
                    gaps.count
                )
            };
            self.log.line(&format!(
                "{}: {what}; filled with silence to stay in sync ({} so far)",
                self.name, now.gaps
            ));
            gaps.count = 0;
            gaps.frames = 0;
        }
        let dropouts = (now.dropouts - now.gaps) - (reported.dropouts - reported.gaps);
        if dropouts > 0 {
            self.log.line(&format!(
                "{}: {dropouts} dropout(s): short gap of digital silence ({} so far)",
                self.name, now.dropouts
            ));
        }
        let clips = now.clip_events - reported.clip_events;
        if clips > 0 {
            self.log.line(&format!(
                "{}: clipping, {clips} time(s) ({} so far)",
                self.name, now.clip_events
            ));
        }
        reported.clone_from(now);
    }

    /// Checks a running stream for a delivery gap (see [`GapDetector`]) and
    /// fills one with silence before the audio after it is written. Returns
    /// true while audio should stay in the ring until the gap is confirmed.
    /// `force` decides at once, for a stream that has delivered its last audio.
    #[allow(clippy::too_many_arguments)]
    fn check_gap(
        &mut self,
        gaps: &mut GapDetector,
        now: Instant,
        consumer: &rtrb::Consumer<f32>,
        dropped: &AtomicU64,
        analyzer: &mut Analyzer,
        force: bool,
        log: &mut GapLog,
    ) -> std::io::Result<bool> {
        let channels = u64::from(self.channels);
        // `now` was taken before the ring is inspected, so audio landing in
        // between can only make the lag look smaller, never invent a gap.
        let pending = consumer.slots() as u64 / channels;
        if pending == 0 {
            return Ok(false);
        }
        let received = self.writer.frames() + pending + dropped.load(Ordering::Relaxed) / channels;
        let lag = self.timeline_frames(now) as i64 - received as i64;
        match gaps.check(now, lag, force) {
            GapCheck::Drain => Ok(false),
            GapCheck::Hold => Ok(true),
            GapCheck::Fill(frames) => {
                self.writer.write_silence(frames)?;
                analyzer.delivery_gap();
                log.count += 1;
                log.frames += frames;
                log.total_frames += frames;
                Ok(false)
            }
        }
    }

    fn set_state(&self, state: TrackState) {
        self.status.lock().expect("status lock").state = state;
    }

    fn run(&mut self) -> std::io::Result<()> {
        let dropped = Arc::new(AtomicU64::new(0));
        let ring_len = (self.config.buffer.as_secs_f64() * f64::from(self.sample_rate)) as usize
            * usize::from(self.channels);
        // While the device is missing, stay slightly behind real time so audio
        // that arrives right after a reconnect is not preceded by too much silence.
        let slack = u64::from(self.sample_rate) / 4;
        // How far a track may run ahead of the shared timeline (device clock
        // drift). Anything beyond that is a misbehaving driver and is discarded,
        // so a device producing audio too fast cannot fill the disk.
        let max_ahead = (self.config.buffer.as_secs_f64() * f64::from(self.sample_rate)) as u64;
        let mut overflow_pending = 0u64;
        let mut discard_pending = 0u64;
        let mut last_report = Instant::now();
        let mut stream: Option<OpenStream> = None;
        let mut next_attempt = Instant::now();
        let mut last_error = String::new();
        let mut ever_connected = false;
        let mut last_sync = Instant::now();
        let mut silence = 0u64;
        let mut analyzer = Analyzer::new(self.channels, self.sample_rate);
        let mut warnings = Warnings::default();
        let mut reported = Warnings::default();
        let mut last_events = Instant::now();
        // Holding audio back must stay well within the ring buffer.
        let mut gaps = GapDetector::new(
            self.config.gap_threshold,
            self.config.gap_confirm,
            self.config.buffer / 2,
            self.sample_rate,
        );
        let mut gap_log = GapLog::default();
        let mut event_throttle = EventThrottle::new(Duration::from_secs(5));
        let mut levels = vec![0.0f32; usize::from(self.channels)];
        let mut last_meter = Instant::now();
        let mut history = LevelHistory::new(last_meter);
        let mut idle = false;
        let callback_busy = Arc::new(AtomicU64::new(0));
        let mut writer_busy = Duration::ZERO;
        let mut load_window = (Instant::now(), 0u64, 0u64);
        let mut load = Load::default();

        loop {
            let now = Instant::now();
            let stop_at = self.stop_at.get().copied();

            if stream.is_none() && stop_at.is_none() && now >= next_attempt {
                let (producer, consumer) = rtrb::RingBuffer::new(ring_len.max(1));
                let (events_tx, events) = mpsc::channel();
                let sink = StreamSink {
                    producer,
                    dropped_samples: dropped.clone(),
                    events: events_tx,
                    busy_nanos: callback_busy.clone(),
                };
                match self.source.open(sink) {
                    Ok(s) => {
                        // Align the new stream with the shared timeline.
                        silence += self.writer.pad_to(self.timeline_frames(Instant::now()))?;
                        let verb = if ever_connected {
                            "reconnected"
                        } else {
                            "connected"
                        };
                        self.log.line(&format!("{}: {verb}", self.name));
                        let mut st = self.status.lock().expect("status lock");
                        st.state = TrackState::Recording;
                        if ever_connected {
                            st.reconnects += 1;
                        }
                        drop(st);
                        ever_connected = true;
                        last_error.clear();
                        analyzer.stream_restarted();
                        gaps.reset();
                        stream = Some(OpenStream {
                            _stream: s,
                            consumer,
                            events,
                            last_data: Instant::now(),
                        });
                    }
                    Err(e) => {
                        if e != last_error {
                            while let Ok(ev) = events.try_recv() {
                                if !ev.fatal {
                                    self.log.line(&format!("{}: {}", self.name, ev.message));
                                }
                            }
                            self.log.line(&format!(
                                "{}: cannot open device: {e} (retrying)",
                                self.name
                            ));
                            last_error = e.clone();
                        }
                        self.set_state(TrackState::Reconnecting(e));
                        next_attempt = now + self.config.retry_interval;
                    }
                }
            }

            let limit = self.timeline_frames(now) + max_ahead;
            if let Some(s) = stream.as_mut() {
                let hold = !self.loopback
                    && self.check_gap(
                        &mut gaps,
                        now,
                        &s.consumer,
                        &dropped,
                        &mut analyzer,
                        false,
                        &mut gap_log,
                    )?;
                if hold {
                    // Audio arrived after a pause; wait briefly in case the
                    // driver is still catching up before deciding on a gap.
                    s.last_data = now;
                } else {
                    let (read, discarded) =
                        drain(&mut s.consumer, &mut self.writer, &mut analyzer, limit)?;
                    if read > 0 {
                        s.last_data = now;
                    }
                    discard_pending += discarded;
                }
            }
            let lost = dropped.swap(0, Ordering::Relaxed) / u64::from(self.channels);
            if lost > 0 {
                // Replace lost audio with silence, but never beyond real time.
                let target = (self.writer.frames() + lost).min(self.timeline_frames(now));
                silence += self.writer.pad_to(target)?;
                overflow_pending += lost;
            }
            if (overflow_pending > 0 || discard_pending > 0)
                && now.duration_since(last_report) >= Duration::from_secs(5)
            {
                if overflow_pending > 0 {
                    self.log.line(&format!(
                        "{}: buffer overflow, {overflow_pending} frames lost (gap filled with silence)",
                        self.name
                    ));
                }
                if discard_pending > 0 {
                    self.log.line(&format!(
                        "{}: device delivers audio faster than real time, discarded {discard_pending} frames",
                        self.name
                    ));
                }
                overflow_pending = 0;
                discard_pending = 0;
                last_report = now;
            }

            if let Some(s) = stream.as_mut() {
                let mut failure = None;
                while let Ok(ev) = s.events.try_recv() {
                    if ev.fatal {
                        failure = Some(ev.message);
                    } else {
                        event_throttle.record(now, &ev.message, &self.name, &self.log);
                    }
                }
                event_throttle.maybe_flush(now, &self.name, &self.log);
                // A quiet loopback source is not a stalled one.
                if failure.is_none()
                    && !self.loopback
                    && now.duration_since(s.last_data) > self.config.stall_timeout
                {
                    failure = Some("no audio received (stalled)".to_string());
                }
                if let Some(msg) = failure {
                    let mut dead = stream.take().expect("stream present");
                    drop(dead._stream);
                    if !self.loopback {
                        self.check_gap(
                            &mut gaps,
                            now,
                            &dead.consumer,
                            &dropped,
                            &mut analyzer,
                            true,
                            &mut gap_log,
                        )?;
                    }
                    drain(&mut dead.consumer, &mut self.writer, &mut analyzer, limit)?;
                    event_throttle.flush(&self.name, &self.log);
                    self.log.line(&format!("{}: lost device: {msg}", self.name));
                    self.set_state(TrackState::Reconnecting(msg.clone()));
                    last_error = msg;
                    next_attempt = now;
                }
            }

            let was_idle = idle;
            idle = self.loopback
                && stream
                    .as_ref()
                    .is_some_and(|s| now.duration_since(s.last_data) > self.config.idle_gap);
            if idle {
                // Nothing is playing: keep the track on the timeline so audio
                // that starts later lands in the right place.
                silence += self.writer.pad_to(self.timeline_frames(now))?;
                if !was_idle {
                    // Trailing zeros before the pause are not a dropout.
                    analyzer.stream_restarted();
                }
            }

            if stream.is_none() && stop_at.is_none() {
                silence += self
                    .writer
                    .pad_to(self.timeline_frames(now).saturating_sub(slack))?;
            }

            if let Some(t) = stop_at {
                if let Some(mut s) = stream.take() {
                    drop(s._stream);
                    if !self.loopback {
                        self.check_gap(
                            &mut gaps,
                            now,
                            &s.consumer,
                            &dropped,
                            &mut analyzer,
                            true,
                            &mut gap_log,
                        )?;
                    }
                    drain(&mut s.consumer, &mut self.writer, &mut analyzer, limit)?;
                }
                event_throttle.flush(&self.name, &self.log);
                self.log_new_events(&mut reported, &analyzer.warnings(), &mut gap_log);
                let end = self.timeline_frames(t);
                silence += self.writer.pad_to(end)?;
                self.writer.truncate_to(end)?;
                self.writer.sync()?;
                if let Some(e) = &self.export {
                    let _ = e.final_frames.set(self.writer.frames());
                }
                let mut st = self.status.lock().expect("status lock");
                st.state = TrackState::Stopped;
                st.frames_written = self.writer.frames();
                st.silence_frames = silence + gap_log.total_frames;
                return Ok(());
            }

            if now.duration_since(last_sync) >= self.config.flush_interval {
                self.writer.sync()?;
                last_sync = now;
                if let Some(e) = &self.export {
                    // Frames up to the current timeline position can never be
                    // truncated at stop, so the exporter may consume them.
                    let ready = self.writer.frames().min(self.timeline_frames(now));
                    e.ready_frames.store(ready, Ordering::Release);
                }
            }
            // Meters fall by 20 dB per second after a peak.
            let decay = 10f32.powf(-now.duration_since(last_meter).as_secs_f32());
            last_meter = now;
            let peaks = analyzer.take_peaks();
            for (level, &peak) in levels.iter_mut().zip(&peaks) {
                *level = peak.max(*level * decay);
            }
            let history_changed = history.add(now, peaks.iter().copied().fold(0.0, f32::max));
            let current = analyzer.warnings();
            self.log_warning_changes(&warnings, &current);
            if now.duration_since(last_events) >= Duration::from_secs(1) {
                self.log_new_events(&mut reported, &current, &mut gap_log);
                last_events = now;
            }
            warnings = current;
            {
                let mut st = self.status.lock().expect("status lock");
                st.frames_written = self.writer.frames();
                st.silence_frames = silence + gap_log.total_frames;
                st.levels.clone_from(&levels);
                if history_changed {
                    st.history.clear();
                    st.history.extend(history.slices());
                }
                st.idle = idle;
                st.load = load;
                if let Some(e) = &self.export {
                    st.exported_frames = e.done_frames.load(Ordering::Relaxed);
                }
                st.warnings = warnings.clone();
            }
            writer_busy += now.elapsed();
            let window = now.duration_since(load_window.0);
            if window >= Duration::from_secs(1) {
                let cb = callback_busy.load(Ordering::Relaxed);
                let ex = self
                    .export
                    .as_ref()
                    .map_or(0, |e| e.busy_nanos.load(Ordering::Relaxed));
                let secs = window.as_secs_f32();
                load = Load {
                    callback: (cb - load_window.1) as f32 / 1e9 / secs,
                    writer: writer_busy.as_secs_f32() / secs,
                    export: (ex - load_window.2) as f32 / 1e9 / secs,
                };
                load_window = (now, cb, ex);
                writer_busy = Duration::ZERO;
            }
            thread::sleep(self.config.poll_interval);
        }
    }
}

/// Empties the ring buffer, writing to disk (and the analyzer) until the file
/// holds `max_frames` and discarding the rest. Returns (samples read, frames discarded).
fn drain(
    consumer: &mut rtrb::Consumer<f32>,
    writer: &mut RawWriter,
    analyzer: &mut Analyzer,
    max_frames: u64,
) -> std::io::Result<(usize, u64)> {
    let available = consumer.slots();
    let available = available - available % writer.channels;
    if available == 0 {
        return Ok((0, 0));
    }
    let room = max_frames.saturating_sub(writer.frames()) * writer.channels as u64;
    let keep = available.min(usize::try_from(room).unwrap_or(usize::MAX));
    let chunk = consumer.read_chunk(available).expect("slots checked");
    let (a, b) = chunk.as_slices();
    let from_a = keep.min(a.len());
    writer.write_samples(&a[..from_a])?;
    writer.write_samples(&b[..keep - from_a])?;
    analyzer.process(&a[..from_a]);
    analyzer.process(&b[..keep - from_a]);
    chunk.commit_all();
    Ok((available, ((available - keep) / writer.channels) as u64))
}
