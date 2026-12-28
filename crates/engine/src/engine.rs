use std::io::{BufRead, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tape_core::game::Tracker;
use tape_core::ipc::{AudioSource, Command, Event, Monitor, MonitorReplay, QualityCounts, SavedKind, Status, VideoStatus};
use tape_core::naming::{self, ClipKind};
use tape_core::record::Finished;
use tape_core::settings::{Settings, NO_DEVICE};
use tape_core::sink::{Clip, Sink, AUDIO_WAIT};

use crate::backend::{AudioContext, AudioShared, Backend, Clock, Sinks, VideoContext, VideoStats};
use crate::log;
use crate::mix;
use crate::quality::Meter;

const STATUS_EVERY: Duration = Duration::from_millis(500);
/// How long the video thread may go without a sign of life. Past this it is stuck inside a
/// driver call. The engine stops reporting, and the host replaces the process.
const HANG_LIMIT_MS: u64 = 8000;
/// A stalled drive mustn't leave an unlimited number of threads holding replay packets.
const MAX_CLIP_SAVES: usize = 4;
/// Share of physical RAM the replay buffer may use, however long and high-bitrate it is set.
const REPLAY_RAM_SHARE: f64 = 0.4;
/// A recording belongs to the game that was in front this recently.
const RECENT_GAME: Duration = Duration::from_secs(15);

const BACKOFF: [Duration; 5] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
];
/// A pipeline that ran at least this long was healthy, so its next failure starts the backoff over.
const HEALTHY: Duration = Duration::from_secs(30);

/// A pipeline thread that restarts its work on any failure or panic until told to stop.
struct Worker {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
    stopping: Option<Instant>,
}

impl Worker {
    fn spawn(
        name: String,
        stop: Arc<AtomicBool>,
        restarts: Arc<AtomicU32>,
        mut on_failure: impl FnMut(String) + Send + 'static,
        mut heartbeat: impl FnMut() + Send + 'static,
        mut body: impl FnMut() -> Result<(), String> + Send + 'static,
    ) -> Worker {
        let flag = stop.clone();
        let thread = thread::Builder::new()
            .name(name.clone())
            .spawn(move || {
                let mut failures = 0usize;
                while !flag.load(Ordering::Relaxed) {
                    let started = Instant::now();
                    let result = catch_unwind(AssertUnwindSafe(&mut body));
                    if flag.load(Ordering::Relaxed) {
                        break;
                    }
                    let message = match result {
                        Ok(Ok(())) => "stopped unexpectedly".to_string(),
                        Ok(Err(e)) => e,
                        Err(panic) => panic_text(&panic),
                    };
                    log!("{name}: {message}");
                    on_failure(message);
                    restarts.fetch_add(1, Ordering::Relaxed);
                    if started.elapsed() >= HEALTHY {
                        failures = 0;
                    }
                    let wait = BACKOFF[failures.min(BACKOFF.len() - 1)];
                    failures += 1;
                    let until = Instant::now() + wait;
                    while Instant::now() < until && !flag.load(Ordering::Relaxed) {
                        heartbeat();
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            })
            .expect("spawn pipeline thread");
        Worker { stop, thread, stopping: None }
    }

    fn request_stop(&mut self) {
        self.stopping.get_or_insert_with(Instant::now);
        self.stop.store(true, Ordering::Relaxed);
    }

    fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.join();
    }
}

fn panic_text(panic: &Box<dyn std::any::Any + Send>) -> String {
    let text = panic
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown".into());
    format!("panic: {text}")
}

/// Another monitor kept for instant replay: a capture, an encoder and a replay buffer of its own,
/// with the same sound as the main one. Never recorded.
struct Extra {
    id: String,
    sink: Arc<Sink>,
    stats: Arc<VideoStats>,
    video: Option<Worker>,
}

impl Extra {
    fn stop_video(&mut self) {
        if let Some(w) = self.video.take() {
            w.stop();
        }
        self.stats.running.store(false, Ordering::Relaxed);
    }
}

/// One clip of a save: which monitor, and where it ends.
struct Target {
    label: String,
    sink: Arc<Sink>,
    /// What the file name says the monitor is. None for the main one.
    tag: Option<String>,
    end: i64,
}

impl Target {
    fn snapshot(&self, seconds: u32) -> Result<Clip, String> {
        match self.sink.clip_until(seconds, self.end) {
            Some(clip) => Ok(clip),
            None if self.sink.replay_seconds() > 0.0 => Err("Nothing new since the last clip".into()),
            None => Err("Nothing has been buffered yet".into()),
        }
    }
}

struct Engine {
    backend: Arc<dyn Backend>,
    /// What's running: `requested` with the current game's replay length and bitrate, less any
    /// encoder change waiting for a recording to end.
    settings: Settings,
    /// The settings as the host last sent them.
    requested: Settings,
    /// The game whose settings are in use, the last one seen in front.
    game: Option<String>,
    /// Encoder settings changed during a recording, to apply from `requested` when it stops.
    deferred: bool,
    /// A restart requested while settings are pending or the previous workers are retiring.
    queued_recording: Option<PathBuf>,
    /// Live bitrate for the video thread, see `VideoContext::bitrate_mbps`.
    bitrate: Arc<AtomicU32>,
    sink: Arc<Sink>,
    /// The main sink and every extra one, which the audio thread feeds.
    sinks: Arc<Sinks>,
    /// Other monitors kept for replay, in the order of `Settings::replay_monitors`.
    extras: Vec<Extra>,
    /// The monitors as last listed, for the main one's id and for names.
    monitors: Vec<Monitor>,
    /// What all the replay buffers together may hold, split between them. None for no limit.
    ram_limit: Option<usize>,
    clock: Clock,
    events: Sender<Event>,
    saves: Vec<JoinHandle<()>>,
    video: Option<Worker>,
    audio: Option<Worker>,
    stats: Arc<VideoStats>,
    audio_shared: Arc<AudioShared>,
    restarts: Arc<AtomicU32>,
    configured: bool,
    games: Tracker,
    last_bytes: u64,
    last_frames: u64,
    last_sample: Instant,
    rate_fps: f32,
    rate_kbps: u32,
    quality: Meter,
    /// Recordings stopped by a failure the host has been told of, with that failure: the file
    /// finishes later and usually says the same.
    reported: Vec<(PathBuf, String)>,
}

impl Engine {
    fn new(backend: Arc<dyn Backend>, events: Sender<Event>) -> Self {
        let settings = Settings::default();
        let sink = Sink::new(settings.replay, settings.replay_seconds);
        let ram_limit = total_ram_bytes().map(|ram| {
            let limit = replay_limit(ram);
            log!("replay buffer limited to {} MB", limit / 1_000_000);
            limit.min(usize::MAX as u64) as usize
        });
        sink.set_memory_limit(ram_limit);
        Self {
            sinks: Sinks::new(vec![sink.clone()]),
            extras: Vec::new(),
            monitors: Vec::new(),
            ram_limit,
            sink,
            backend,
            requested: settings.clone(),
            game: None,
            deferred: false,
            queued_recording: None,
            bitrate: Arc::new(AtomicU32::new(settings.bitrate_mbps)),
            clock: Clock::new(),
            events,
            saves: Vec::new(),
            video: None,
            audio: None,
            stats: Arc::default(),
            audio_shared: Arc::new(AudioShared {
                system_volume: AtomicU32::new(settings.system_volume),
                mic_volume: AtomicU32::new(settings.mic_volume),
                mic_delay_ms: AtomicU32::new(settings.mic_delay_ms),
                system: Mutex::new(None),
                mic: Mutex::new(None),
                ..Default::default()
            }),
            restarts: Arc::default(),
            configured: false,
            games: Tracker::default(),
            settings,
            last_bytes: 0,
            last_frames: 0,
            last_sample: Instant::now(),
            rate_fps: 0.0,
            rate_kbps: 0,
            quality: Meter::new(Instant::now(), QualityCounts::default()),
            reported: Vec::new(),
        }
    }

    fn wants_pipeline(&self) -> bool {
        self.configured && (self.settings.replay || self.sink.is_recording())
    }

    fn ready_to_apply(&self) -> bool {
        self.deferred && !self.sink.is_recording() && !self.sink.draining_audio()
    }

    fn folder(&self) -> PathBuf {
        if self.settings.folder.is_empty() {
            self.backend.default_folder()
        } else {
            PathBuf::from(&self.settings.folder)
        }
    }

    /// Also switches to the settings of a game that has come to the front. The last game seen
    /// keeps its settings while the user is alt-tabbed out of it, since they're still playing it.
    fn track_game(&mut self) {
        self.games.update(self.backend.foreground(), Instant::now());
        let game = self.games.last().map(str::to_string);
        if game != self.game {
            self.game = game;
            if self.configured && !self.requested.per_game.is_empty() {
                self.configure(self.requested.clone());
            }
        }
    }

    /// `game_age`: how long ago a game can have been in front and still be the one this is of.
    fn game_for(&mut self, game_age: Duration) -> String {
        self.track_game();
        self.games.game(game_age, Instant::now())
    }

    /// The main monitor's output id: the chosen one if it's connected, else the primary, which is
    /// what capture falls back to.
    fn main_id(&self) -> String {
        let chosen = self.monitors.iter().find(|m| !self.settings.monitor.is_empty() && m.id == self.settings.monitor);
        let found = chosen.or_else(|| self.monitors.iter().find(|m| m.primary)).or(self.monitors.first());
        found.map_or_else(|| self.settings.monitor.clone(), |m| m.id.clone())
    }

    /// "Monitor 2", as Settings lists it, for the status and file names.
    fn label(&self, id: &str) -> String {
        match self.monitors.iter().find(|m| m.id == id) {
            Some(m) => m.name.clone(),
            // Unplugged since it was chosen. Windows ids look like \\.\DISPLAY3.
            None => id.trim_start_matches(['\\', '.']).to_string(),
        }
    }

    /// Other monitors that should be kept now: only with replay on, and never the main one twice.
    fn wanted_extras(&self) -> Vec<String> {
        if !(self.configured && self.settings.replay) {
            return Vec::new();
        }
        let main = self.main_id();
        self.settings.replay_monitors.iter().filter(|id| **id != main).cloned().collect()
    }

    /// Every counter the quality report is made of, as totals since the engine started.
    fn quality_totals(&self) -> QualityCounts {
        QualityCounts {
            dropped_frames: self.stats.dropped.load(Ordering::Relaxed),
            late_frames: self.stats.late.load(Ordering::Relaxed),
            system_glitches: self.audio_shared.system_glitches.load(Ordering::Relaxed),
            mic_glitches: self.audio_shared.mic_glitches.load(Ordering::Relaxed),
            slow_disk: self.sink.slow_disk_events(),
        }
    }

    fn start_pipeline(&mut self) {
        if self.video.is_none() {
            // Counted from here: what went wrong before replay or recording was on isn't in any clip.
            let totals = self.quality_totals();
            self.quality.reset(Instant::now(), totals);
            self.sink.set_audio(mix::tracks(&self.settings));
            self.video = Some(self.spawn_video());
        }
        if self.audio.is_none() {
            self.audio = Some(self.spawn_audio());
        }
    }

    fn stop_video(&mut self) {
        if let Some(w) = self.video.take() {
            w.stop();
        }
        self.stats.running.store(false, Ordering::Relaxed);
    }

    fn stop_audio(&mut self) {
        if let Some(w) = self.audio.take() {
            w.stop();
        }
        *self.audio_shared.system.lock().unwrap() = None;
        *self.audio_shared.mic.lock().unwrap() = None;
    }

    fn spawn_video(&self) -> Worker {
        self.spawn_video_of("video".into(), self.settings.clone(), self.sink.clone(), self.stats.clone(), false)
    }

    /// The pipeline for one monitor, the one `settings.monitor` names.
    fn spawn_video_of(&self, name: String, settings: Settings, sink: Arc<Sink>, stats: Arc<VideoStats>, exact_monitor: bool) -> Worker {
        let stop = Arc::new(AtomicBool::new(false));
        let ctx = VideoContext { sink, clock: self.clock, stop: stop.clone(), stats: stats.clone(), bitrate_mbps: self.bitrate.clone(), exact_monitor };
        let backend = self.backend.clone();
        let (fail_stats, beat_stats, clock) = (stats.clone(), stats.clone(), self.clock);
        stats.beat(&self.clock);
        Worker::spawn(
            name,
            stop,
            self.restarts.clone(),
            move |message| {
                fail_stats.running.store(false, Ordering::Relaxed);
                fail_stats.transient.store(false, Ordering::Relaxed);
                *fail_stats.problem.lock().unwrap() = Some(message);
            },
            move || beat_stats.beat(&clock),
            move || backend.run_video(&settings, &ctx),
        )
    }

    fn spawn_audio(&self) -> Worker {
        let stop = Arc::new(AtomicBool::new(false));
        let ctx = AudioContext { sinks: self.sinks.clone(), clock: self.clock, stop: stop.clone(), shared: self.audio_shared.clone() };
        let (backend, settings) = (self.backend.clone(), self.settings.clone());
        let shared = self.audio_shared.clone();
        let (has_system, has_mic) = (self.settings.system_audio != NO_DEVICE, self.settings.microphone != NO_DEVICE);
        Worker::spawn(
            "audio".into(),
            stop,
            self.restarts.clone(),
            // Video carries on without sound, but the user has to be told.
            move |message| {
                let report = |slot: &Mutex<Option<AudioSource>>| {
                    *slot.lock().unwrap() = Some(AudioSource { problem: Some(message.clone()), ..Default::default() });
                };
                if has_system {
                    report(&shared.system);
                }
                if has_mic {
                    report(&shared.mic);
                }
            },
            || {},
            move || mix::run(backend.as_ref(), &settings, &ctx),
        )
    }

    fn reconcile(&mut self) {
        self.reconcile_main();
        self.reconcile_extras();
    }

    /// An idle pipeline can stop asynchronously. Joining a stuck driver here would keep the
    /// engine from finishing the recording or responding to a shutdown. A quick restart reuses
    /// the mixer while it drains, and waits for any retiring worker before starting its successor.
    fn reconcile_main(&mut self) {
        if self.video.as_ref().is_some_and(|w| w.thread.is_finished()) {
            self.stop_video();
        }
        if self.audio.as_ref().is_some_and(|w| w.thread.is_finished()) {
            self.stop_audio();
        }
        let (stop_video, stop_audio) = if self.ready_to_apply() {
            // Retire changed workers before applying the settings, so even a hung driver
            // can't block the stop command or the old file's completion event.
            let new = self.requested.for_game(self.game.as_deref());
            (new.restarts_video(&self.settings), new.audio_differs(&self.settings))
        } else if self.wants_pipeline() {
            self.start_pipeline();
            return;
        } else {
            (true, !self.sink.draining_audio())
        };
        if stop_video {
            if let Some(video) = &mut self.video {
                video.request_stop();
            }
        }
        if stop_audio {
            if let Some(audio) = &mut self.audio {
                audio.request_stop();
            }
        }
    }

    /// Starts and stops the other monitors' pipelines to match the settings. A monitor dropped
    /// from the list takes its buffer with it.
    fn reconcile_extras(&mut self) {
        let wanted = self.wanted_extras();
        let before: Vec<String> = self.extras.iter().map(|e| e.id.clone()).collect();
        let mut kept = Vec::new();
        for mut extra in std::mem::take(&mut self.extras) {
            if wanted.contains(&extra.id) {
                kept.push(extra);
            } else {
                log!("no longer keeping replay of {}", extra.id);
                extra.stop_video();
            }
        }
        let tracks = mix::tracks(&self.settings);
        for id in &wanted {
            let mut extra = match kept.iter().position(|e| e.id == *id) {
                Some(at) => kept.remove(at),
                None => {
                    log!("keeping replay of {id} too");
                    let sink = Sink::new(self.settings.replay, self.settings.replay_seconds);
                    Extra { id: id.clone(), sink, stats: Arc::default(), video: None }
                }
            };
            if extra.video.is_none() {
                extra.sink.set_audio(tracks.clone());
                let mut settings = self.settings.clone();
                settings.monitor = id.clone();
                extra.video = Some(self.spawn_video_of(format!("video {id}"), settings, extra.sink.clone(), extra.stats.clone(), true));
            }
            self.extras.push(extra);
        }
        if before != wanted {
            let mut all = vec![self.sink.clone()];
            all.extend(self.extras.iter().map(|e| e.sink.clone()));
            self.sinks.set(all);
            self.split_memory();
        }
    }

    /// Shares the RAM the replay buffers may use evenly between the monitors kept.
    fn split_memory(&self) {
        let share = self.ram_limit.map(|limit| limit / (1 + self.extras.len()));
        self.sink.set_memory_limit(share);
        for extra in &self.extras {
            extra.sink.set_memory_limit(share);
        }
    }

    fn configure(&mut self, requested: Settings) {
        self.requested = requested.normalized();
        let new = self.requested.for_game(self.game.as_deref());
        if new.replay_seconds != self.settings.replay_seconds || new.bitrate_mbps != self.settings.bitrate_mbps {
            log!("settings for {}: {} s replay, {} Mbps", self.game.as_deref().unwrap_or("no game yet"), new.replay_seconds, new.bitrate_mbps);
        }
        let restart_video = new.restarts_video(&self.settings);
        let retune = new.bitrate_mbps != self.settings.bitrate_mbps;
        let restart_audio = new.audio_differs(&self.settings);
        self.configured = true;
        // Cheap, and the main monitor's id and every name come from it.
        self.monitors = self.backend.monitors();
        if (restart_video || retune || restart_audio) && (self.sink.is_recording() || self.sink.draining_audio() || self.stopping()) {
            // A change like this would split the file. It waits for the recording to end;
            // everything else (folder, volumes, replay length) applies now.
            let mut now = new.clone();
            now.monitor = self.settings.monitor.clone();
            now.resolution = self.settings.resolution;
            now.fps = self.settings.fps;
            now.codec = self.settings.codec;
            now.bitrate_mbps = self.settings.bitrate_mbps;
            now.preset = self.settings.preset;
            now.capture = self.settings.capture;
            now.show_cursor = self.settings.show_cursor;
            now.system_audio = self.settings.system_audio.clone();
            now.exclude_tape_audio = self.settings.exclude_tape_audio;
            now.microphone = self.settings.microphone.clone();
            now.separate_tracks = self.settings.separate_tracks;
            self.deferred = true;
            self.apply(now, false, false);
            return;
        }
        self.deferred = false;
        self.apply(new, restart_video, restart_audio);
    }

    fn apply(&mut self, new: Settings, restart_video: bool, restart_audio: bool) {
        if restart_audio {
            self.stop_audio();
        }
        if restart_video {
            self.stop_video();
            for extra in &mut self.extras {
                extra.stop_video();
            }
        }
        if restart_audio && !restart_video {
            self.sink.set_audio(mix::tracks(&new));
            for extra in &self.extras {
                extra.sink.set_audio(mix::tracks(&new));
            }
        }
        self.audio_shared.system_volume.store(new.system_volume, Ordering::Relaxed);
        self.audio_shared.mic_volume.store(new.mic_volume, Ordering::Relaxed);
        self.audio_shared.mic_delay_ms.store(new.mic_delay_ms, Ordering::Relaxed);
        // Before the pipeline (re)starts, which reads it; a running one picks it up as it goes.
        self.bitrate.store(new.bitrate_mbps, Ordering::Relaxed);
        self.sink.set_replay(new.replay, new.replay_seconds);
        for extra in &self.extras {
            extra.sink.set_replay(new.replay, new.replay_seconds);
        }
        self.settings = new;
        self.reconcile();
    }

    /// `seconds`: at most this much, never more than the replay length. None for all of it.
    /// `request` comes back in the event that answers it. `monitors`: output ids to take a clip
    /// from, empty for the main one.
    fn save_clip(&mut self, seconds: Option<u32>, request: u64, monitors: Vec<String>) {
        let failed = move |message: String| Event::Error { message, clip: true, stopped: false, request };
        if !self.settings.replay {
            let _ = self.events.send(failed("Instant replay is off".into()));
            return;
        }
        let full = self.settings.replay_seconds;
        let seconds = seconds.map_or(full, |s| s.clamp(1, full));
        let main = self.main_id();
        let mut sinks: Vec<(String, Option<String>, Arc<Sink>)> = Vec::new();
        let mut missing = Vec::new();
        let wanted = if monitors.is_empty() { vec![String::new()] } else { monitors };
        for id in wanted {
            let found = if id.is_empty() || id == main {
                Some((main.clone(), None, self.sink.clone()))
            } else {
                self.extras.iter().find(|e| e.id == id).map(|e| (id.clone(), Some(self.label(&id)), e.sink.clone()))
            };
            match found {
                Some(target) if !sinks.iter().any(|(id, _, _)| *id == target.0) => sinks.push(target),
                Some(_) => {}
                None => missing.push(self.label(&id)),
            }
        }
        if sinks.is_empty() {
            let message = format!("{} isn't kept for instant replay. Turn it on in Settings under Video.", missing.join(" and "));
            let _ = self.events.send(failed(message));
            return;
        }
        self.saves.retain(|job| !job.is_finished());
        if self.saves.len() >= MAX_CLIP_SAVES {
            let _ = self.events.send(failed("Too many clips are still saving. Try again in a moment.".into()));
            return;
        }
        // Fixed first, so every monitor's clip ends at the same moment: its newest frame now. The
        // next clip of each starts at the keyframe this asks for.
        let ends: Vec<i64> = sinks.iter().map(|(_, _, sink)| sink.clip_end()).collect();
        // Anything played in the last `seconds` is in the clip.
        let game = self.game_for(Duration::from_secs(seconds as u64));
        let (folder, when) = (self.folder(), chrono::Local::now());
        let targets: Vec<Target> = sinks
            .into_iter()
            .zip(ends)
            .map(|((id, tag, sink), end)| Target {
                label: self.label(&id),
                sink,
                tag,
                end,
            })
            .collect();
        let events = self.events.clone();
        let job = thread::Builder::new().name("save clip".into()).spawn(move || {
            let deadline = Instant::now() + AUDIO_WAIT;
            while !targets.iter().all(|t| t.sink.audio_caught_up(t.end)) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            save_clips(targets, seconds, request, &events, |tag, clip| {
                let name = naming::file_name(&game, ClipKind::Replay, when, tag);
                let (path, bytes) = clip.save_to(&folder.join(&game).join(name)).map_err(|e| e.to_string())?;
                log!("saved clip {} ({bytes} bytes)", path.display());
                Ok((path.display().to_string(), bytes))
            });
        });
        match job {
            Ok(job) => self.saves.push(job),
            Err(e) => {
                let _ = self.events.send(failed(format!("Couldn't start saving the clip: {e}")));
            }
        }
    }

    fn start_recording(&mut self) {
        if !self.sink.is_recording() && self.queued_recording.is_none() {
            let game = self.game_for(RECENT_GAME);
            let name = naming::file_name(&game, ClipKind::Recording, chrono::Local::now(), None);
            let path = self.folder().join(&game).join(name);
            // A retiring worker may still be inside frame acquisition. It must
            // never consume the keyframe request for the next recording.
            if self.deferred || self.stopping() {
                self.queued_recording = Some(path);
            } else {
                self.sink.start_recording(path);
                self.reconcile();
            }
        }
    }

    /// The file is finished on a thread of its own and reported by `poll`: on a slow disk that
    /// takes longer than the host waits for a status before it calls the engine hung.
    fn stop_recording(&mut self) {
        let was_recording = self.queued_recording.take().is_some() || self.sink.is_recording();
        if !self.sink.end_recording() && was_recording {
            // Still waiting for its first frame, so there's no file and nothing else to say so.
            log!("recording stopped before capture started");
            let message = "Nothing was recorded, because capture hadn't started yet".to_string();
            let _ = self.events.send(Event::Error { message, clip: false, stopped: false, request: 0 });
        }
    }

    /// `part`: the recording goes on in a file split off from this one, rather than having ended.
    fn report(&mut self, finished: Finished, part: bool) {
        log!("recording finished {} ({} bytes)", finished.path.display(), finished.bytes);
        let reported = self.reported.iter().position(|(path, _)| *path == finished.path).map(|at| self.reported.remove(at).1);
        if let Some(message) = &finished.error {
            log!("recording error: {message}");
            if reported.as_ref() != Some(message) {
                // Never `stopped`: whoever ended the recording has already said so, and by now the
                // host may have asked for another, which that would call off.
                let _ = self.events.send(Event::Error { message: message.clone(), clip: false, stopped: false, request: 0 });
            }
        }
        if finished.bytes > 0 {
            let path = finished.path.display().to_string();
            let _ = self.events.send(Event::Saved { kind: SavedKind::Recording, path, bytes: finished.bytes, request: 0, part, extra: false });
        }
    }

    fn hung(&self) -> bool {
        let now_ms = self.clock.now_us() as u64 / 1000;
        let stuck = |stats: &VideoStats| now_ms.saturating_sub(stats.beat_ms.load(Ordering::Relaxed)) > HANG_LIMIT_MS;
        let audio_stuck = self.audio.as_ref().and_then(|a| a.stopping).is_some_and(|at| at.elapsed() > Duration::from_millis(HANG_LIMIT_MS));
        audio_stuck || (self.video.is_some() && stuck(&self.stats)) || self.extras.iter().any(|e| e.video.is_some() && stuck(&e.stats))
    }

    fn stopping(&self) -> bool {
        self.video.as_ref().is_some_and(|w| w.stopping.is_some()) || self.audio.as_ref().is_some_and(|w| w.stopping.is_some())
    }

    fn poll(&mut self) {
        for finished in self.sink.take_finished() {
            self.report(finished, true);
        }
        for finished in self.sink.take_ended() {
            self.report(finished, false);
        }
        // Before the failure is taken: stopping the recording leaves it without a path.
        let path = self.sink.recording_stats().path;
        if let Some(message) = self.sink.take_failure() {
            log!("recording problem: {message}");
            if let Some(path) = path {
                self.reported.push((path, message.clone()));
            }
            let _ = self.events.send(Event::Error { message, clip: false, stopped: true, request: 0 });
            self.stop_recording();
        }
        self.reconcile_main();
        if self.ready_to_apply() && !self.stopping() {
            self.configure(self.requested.clone());
        }
        if !self.deferred && !self.stopping() {
            if let Some(path) = self.queued_recording.take() {
                self.sink.start_recording(path);
                self.reconcile();
            }
        }
    }

    fn status(&mut self) -> Status {
        self.track_game();
        let elapsed = self.last_sample.elapsed().as_secs_f32();
        if elapsed >= 1.0 {
            let frames = self.sink.frames();
            let bytes = self.stats.bytes.load(Ordering::Relaxed);
            self.rate_fps = (frames - self.last_frames.min(frames)) as f32 / elapsed;
            self.rate_kbps = (bytes.saturating_sub(self.last_bytes) as f32 * 8.0 / 1000.0 / elapsed) as u32;
            self.last_frames = frames;
            self.last_bytes = bytes;
            self.last_sample = Instant::now();
        }
        let totals = self.quality_totals();
        let quality = self.quality.report(Instant::now(), totals);
        if self.video.is_some() {
            if let Some(line) = self.quality.log_line(Instant::now(), totals, self.rate_fps) {
                log!("quality: {line}");
            }
        }
        let s = &self.stats;
        let rec = self.sink.recording_stats();
        let problem = s.problem.lock().unwrap().clone();
        let take_peak = |source: &Mutex<Option<AudioSource>>| {
            let mut guard = source.lock().unwrap();
            let snapshot = guard.clone();
            if let Some(status) = guard.as_mut() {
                status.peak = 0.0; // the next report shows the loudest since this one
            }
            snapshot
        };
        Status {
            video: VideoStatus {
                running: s.running.load(Ordering::Relaxed),
                width: s.width.load(Ordering::Relaxed),
                height: s.height.load(Ordering::Relaxed),
                fps: self.rate_fps,
                method: s.method.lock().unwrap().clone(),
                encode_ms: s.encode_us.load(Ordering::Relaxed) as f32 / 1000.0,
                dropped: s.dropped.load(Ordering::Relaxed),
                bitrate_kbps: self.rate_kbps,
                problem: problem.clone(),
                transient: problem.is_some() && s.transient.load(Ordering::Relaxed),
            },
            system: take_peak(&self.audio_shared.system),
            mic: take_peak(&self.audio_shared.mic),
            replay_on: self.settings.replay,
            replay_seconds: self.sink.replay_seconds() as f32,
            clip_seconds: self.sink.clip_seconds() as f32,
            replay_target: self.settings.replay_seconds,
            replay_bytes: self.sink.replay_bytes() as u64,
            recording: self.sink.is_recording() || self.queued_recording.is_some(),
            recording_seconds: rec.micros as f32 / 1e6,
            recording_bytes: rec.bytes,
            recording_path: rec.path.as_ref().or(self.queued_recording.as_ref()).map(|p| p.display().to_string()),
            finishing: self.sink.finishing_paths().iter().map(|p| p.display().to_string()).collect(),
            restarts: self.restarts.load(Ordering::Relaxed),
            game: self.games.game(RECENT_GAME, Instant::now()),
            quality,
            monitors: self.monitor_status(),
        }
    }

    fn monitor_status(&self) -> Vec<MonitorReplay> {
        let of = |id: &str, main: bool, sink: &Sink, stats: &VideoStats| MonitorReplay {
            id: id.to_string(),
            name: self.label(id),
            main,
            running: stats.running.load(Ordering::Relaxed),
            problem: stats.problem.lock().unwrap().clone(),
            replay_seconds: sink.replay_seconds() as f32,
            clip_seconds: sink.clip_seconds() as f32,
            frames: sink.frames(),
            dropped: stats.dropped.load(Ordering::Relaxed),
            late: stats.late.load(Ordering::Relaxed),
        };
        let mut out = vec![of(&self.main_id(), true, &self.sink, &self.stats)];
        out.extend(self.extras.iter().map(|e| of(&e.id, false, &e.sink, &e.stats)));
        out
    }
}

fn save_clips(
    targets: Vec<Target>,
    seconds: u32,
    request: u64,
    events: &Sender<Event>,
    mut write: impl FnMut(Option<&str>, &Clip) -> Result<(String, u64), String>,
) {
    // Even looking up the first file name can take long enough to evict the other monitors'
    // footage. Take references to every clip first, locking just one sink at a time.
    let clips: Vec<_> = targets.iter().map(|t| t.snapshot(seconds)).collect();
    let several = targets.len() > 1;
    let mut answered = false;
    let mut failures = Vec::new();
    // Write one file at a time and release its packets as soon as it's done.
    for (t, clip) in targets.into_iter().zip(clips) {
        let result = clip.and_then(|clip| {
            write(t.tag.as_deref(), &clip).map_err(|e| {
                log!("clip failed: {e}");
                t.sink.clip_failed(&clip);
                format!("Couldn't save the clip: {e}")
            })
        });
        match result {
            Ok((path, bytes)) => {
                let _ = events.send(Event::Saved { kind: SavedKind::Clip, path, bytes, request, part: false, extra: answered });
                answered = true;
            }
            Err(message) => failures.push(if several { format!("{}: {message}", t.label) } else { message }),
        }
    }
    // Only the first success (or, failing that, the first error) answers the request.
    for message in failures {
        let _ = events.send(Event::Error { message, clip: !answered, stopped: false, request: if answered { 0 } else { request } });
        answered = true;
    }
}

fn replay_limit(ram: u64) -> u64 {
    (ram as f64 * REPLAY_RAM_SHARE) as u64
}

#[cfg(windows)]
fn total_ram_bytes() -> Option<u64> {
    crate::win::total_ram_bytes()
}

#[cfg(not(windows))]
fn total_ram_bytes() -> Option<u64> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb: u64 = info.lines().find_map(|l| l.strip_prefix("MemTotal:"))?.trim().trim_end_matches("kB").trim().parse().ok()?;
    Some(kb * 1024)
}

/// Runs until stdin closes (the host went away) or a shutdown command, then finishes any
/// recording so the file ends cleanly.
pub fn run(backend: Arc<dyn Backend>, input: impl BufRead + Send + 'static, mut output: impl Write + Send + 'static) -> i32 {
    let (events, events_rx) = channel::<Event>();
    let writer = thread::spawn(move || {
        let mut open = true;
        for event in events_rx {
            // With the host gone there's no one to tell, but the events are still taken until the
            // last sender is dropped: the exit waits for this thread, and so for clips being saved.
            if !open {
                continue;
            }
            let Ok(mut line) = serde_json::to_vec(&event) else { continue };
            line.push(b'\n');
            open = output.write_all(&line).and_then(|_| output.flush()).is_ok();
        }
    });
    let (commands, commands_rx) = channel::<Command>();
    thread::spawn(move || {
        for line in input.lines() {
            let Ok(line) = line else { break };
            match serde_json::from_str::<Command>(&line) {
                Ok(command) => {
                    if commands.send(command).is_err() {
                        break;
                    }
                }
                // Not the line itself: a configure command carries the share upload key.
                Err(e) => {
                    let name = serde_json::from_str::<serde_json::Value>(&line).ok().and_then(|v| v["cmd"].as_str().map(String::from));
                    log!("bad command {}: {e}", name.as_deref().unwrap_or("(unreadable)"));
                }
            }
        }
    });

    log!("engine started, version {}", env!("CARGO_PKG_VERSION"));
    let mut engine = Engine::new(backend, events.clone());

    let mut next_status = Instant::now();
    loop {
        let mut wait = next_status.saturating_duration_since(Instant::now());
        if engine.sink.draining_audio() || engine.stopping() {
            // Enforce the mixer deadline and pick up a quick restart between status reports.
            wait = wait.min(Duration::from_millis(10));
        }
        match commands_rx.recv_timeout(wait) {
            Ok(Command::Configure { settings }) => engine.configure(*settings),
            Ok(Command::SaveClip { seconds, request, monitors }) => engine.save_clip(seconds, request, monitors),
            Ok(Command::StartRecording) => engine.start_recording(),
            Ok(Command::StopRecording) => engine.stop_recording(),
            Ok(Command::AddMarker) => {
                let seconds = engine.sink.add_marker();
                if let Some(at) = seconds {
                    log!("marker at {at:.1} s");
                }
                let _ = events.send(Event::Marked { seconds });
            }
            Ok(Command::SetReplay { on }) => {
                // From what the host asked for, which includes a change still waiting for a recording to end.
                let mut settings = engine.requested.clone();
                settings.replay = on;
                engine.configure(settings);
            }
            Ok(Command::Probe) => {
                let mut probe = engine.backend.probe();
                // So Settings can say when the replay length asked for won't fit.
                if let Some(ram) = total_ram_bytes() {
                    probe.ram_bytes = ram;
                    probe.replay_limit_bytes = replay_limit(ram);
                }
                // A monitor that was asleep at the last configure is listed by now. None at all
                // means they're all asleep. Don't swap out the main id while the main pipeline is
                // still capturing the old output, or reconcile_extras() would drop the new primary.
                let monitors = probe.monitors.clone();
                let _ = events.send(Event::Probe { probe: Box::new(probe) });
                if !monitors.is_empty() {
                    let main = engine.main_id();
                    let before = std::mem::replace(&mut engine.monitors, monitors);
                    if !main.is_empty() && engine.video.is_some() && engine.main_id() != main {
                        engine.monitors = before;
                    } else {
                        engine.reconcile_extras();
                    }
                }
            }
            Ok(Command::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
        engine.poll();
        if Instant::now() >= next_status {
            next_status = Instant::now() + STATUS_EVERY;
            if engine.hung() {
                // Silence is the signal: the host replaces this process.
                log!("capture thread has stopped responding");
            } else {
                let status = engine.status();
                let _ = events.send(Event::Status { status: Box::new(status) });
            }
        }
    }

    log!("engine stopping");
    if let Some(finished) = engine.sink.stop_recording() {
        engine.report(finished, false);
    }
    // What stop_recording waited for: split parts and recordings stopped just before.
    for finished in engine.sink.take_finished() {
        engine.report(finished, true);
    }
    for finished in engine.sink.take_ended() {
        engine.report(finished, false);
    }
    // Pipeline threads aren't joined here: if one is what's stuck, joining would hang the exit.
    engine.stats.running.store(false, Ordering::Relaxed);
    for extra in &engine.extras {
        extra.stats.running.store(false, Ordering::Relaxed);
    }
    drop(engine);
    drop(events);
    let _ = writer.join();
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use tape_core::packet::{Codec, VideoFormat};

    fn fill(sink: &Sink, frames: std::ops::Range<i64>) {
        let format = VideoFormat { codec: Codec::H264, width: 16, height: 16, fps: 10, config: vec![1] };
        for pts in frames {
            sink.video(&format, pts, pts % 10 == 0, vec![1]);
        }
    }

    fn target(sink: &Arc<Sink>, tag: Option<&str>) -> Target {
        Target { label: tag.unwrap_or("Monitor 1").into(), sink: sink.clone(), tag: tag.map(str::to_owned), end: sink.clip_end() }
    }

    #[test]
    fn a_retiring_worker_cannot_take_the_next_recordings_keyframe_request() {
        let (events, _rx) = channel();
        let mut engine = Engine::new(Arc::new(crate::fake::Fake::default()), events);
        engine.settings.replay = false;
        let (release, wait) = channel();
        let mut worker = Worker {
            stop: Arc::new(AtomicBool::new(false)),
            thread: thread::spawn(move || { let _ = wait.recv(); }),
            stopping: None,
        };
        worker.request_stop();
        engine.video = Some(worker);
        engine.start_recording();
        engine.poll();
        assert!(engine.queued_recording.is_some());
        assert!(!engine.sink.take_keyframe_request());
        assert!(!engine.sink.is_recording());
        // The old worker exits. Only now may a successor see the request.
        release.send(()).unwrap();
        engine.stop_video();
        engine.poll();
        assert!(engine.queued_recording.is_none());
        assert!(engine.sink.is_recording());
        assert!(engine.sink.take_keyframe_request());
        engine.stop_recording();
    }

    #[test]
    fn every_monitors_clip_is_frozen_before_the_first_write() {
        let (main, other) = (Sink::new(true, 5), Sink::new(true, 5));
        fill(&main, 0..50);
        fill(&other, 0..50);
        let (tx, rx) = channel();
        let targets = vec![target(&main, None), target(&other, Some("Monitor 2"))];
        save_clips(targets, 5, 7, &tx, |tag, clip| {
            assert_eq!(clip.packets().map(|p| p.pts).collect::<Vec<_>>(), (0..50).collect::<Vec<_>>());
            if tag.is_none() {
                // The first disk operation lasts longer than the other ring retains.
                fill(&other, 50..150);
                assert!(other.clip_until(5, 4_900_000).is_none());
                return Err("write failed".into());
            }
            assert_eq!(tag, Some("Monitor 2"));
            Ok(("other.mp4".into(), 42))
        });
        assert!(matches!(rx.try_recv(), Ok(Event::Saved { request: 7, extra: false, bytes: 42, .. })));
        assert!(matches!(rx.try_recv(), Ok(Event::Error { message, clip: false, request: 0, .. }) if message.contains("Monitor 1: Couldn't save")));
        assert!(rx.try_recv().is_err());
        assert_eq!(main.clip(5).unwrap().packets().count(), 50, "the failed write must restore its cut");
    }

    #[test]
    fn a_failed_monitor_does_not_undo_another_monitors_cut() {
        let (main, other) = (Sink::new(true, 5), Sink::new(true, 5));
        fill(&main, 0..30);
        fill(&other, 0..30);
        let (tx, rx) = channel();
        let targets = vec![target(&main, None), target(&other, Some("Monitor 2"))];
        save_clips(targets, 5, 8, &tx, |tag, _| match tag {
            None => Ok(("main.mp4".into(), 42)),
            Some(_) => Err("write failed".into()),
        });
        fill(&main, 30..50);
        fill(&other, 30..50);
        assert_eq!(main.clip(5).unwrap().packets().next().unwrap().pts, 30);
        assert_eq!(other.clip(5).unwrap().packets().next().unwrap().pts, 0);
        let targets = vec![target(&main, None), target(&other, Some("Monitor 2"))];
        save_clips(targets, 5, 9, &tx, |_, _| panic!("no new footage"));
        assert!(matches!(rx.try_recv(), Ok(Event::Saved { request: 8, extra: false, .. })));
        assert!(matches!(rx.try_recv(), Ok(Event::Error { clip: false, request: 0, .. })));
        assert!(matches!(rx.try_recv(), Ok(Event::Error { clip: true, request: 9, .. })));
        assert!(matches!(rx.try_recv(), Ok(Event::Error { clip: false, request: 0, .. })));
        assert!(rx.try_recv().is_err());
    }
}
