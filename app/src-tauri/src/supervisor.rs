//! Keeps the engine alive. It runs as a child process, so the failures that would otherwise take
//! the whole app down silently (a crash or hang inside a graphics driver) are only a restart.
//! If it still can't get back to work, the user hears about it instead of finding out later that
//! nothing was being saved.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command as Process, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::{Duration, Instant};

use tape_core::ipc::{Command, Event, SavedKind, Status};
use tauri::{AppHandle, Emitter, Manager};

use crate::cue::{self, Cue};
use crate::library::same_path;
use crate::state::{self, Light, Shared};
use crate::tray;

/// The engine reports twice a second. This much silence means it's stuck.
const SILENCE_LIMIT: Duration = Duration::from_secs(5);
/// How long replay may be down before an alert sound. Short restarts stay silent.
const ALERT_AFTER: Duration = Duration::from_secs(10);
/// An engine that lasted this long was fine, so the next crash restarts it immediately.
const STABLE: Duration = Duration::from_secs(60);
const BACKOFF: [Duration; 4] = [Duration::from_millis(250), Duration::from_secs(1), Duration::from_secs(2), Duration::from_secs(5)];
/// A loop that should take at most a second took this long: the PC was asleep, not the engine.
const SLEPT: Duration = Duration::from_secs(3);
/// This many engine restarts within `CRASH_WINDOW` also earn the alert, even if each one comes
/// back fine: every restart empties the replay buffer.
const CRASH_LIMIT: usize = 3;
const CRASH_WINDOW: Duration = Duration::from_secs(120);

/// Below this a recording holds only its header: the first fragment is megabytes.
const EMPTY_RECORDING_BYTES: u64 = 16 * 1024;
/// How long an engine that's shutting down gets to finish its file.
const FINISH_LIMIT: Duration = Duration::from_secs(4);
/// What an engine that closed its output gets to exit by itself before it's ended.
const EXIT_LIMIT: Duration = Duration::from_secs(2);
/// Long enough for the supervisor to notice, plus the wait in `finish`.
const ENGINE_STOP_LIMIT: Duration = Duration::from_secs(6);

/// Clip saves the engine was asked for and hasn't answered (Saved or a clip Error) yet.
static SAVES_OUT: AtomicU32 = AtomicU32::new(0);

/// Asks the engine for a clip from each of `monitors` (output ids; empty for the main one). With
/// no engine to ask (it's restarting) or one that dies before answering, the save fails out loud
/// like any other, rather than a key press doing nothing.
pub fn save_clip(app: &AppHandle, seconds: Option<u32>, request: u64, monitors: Vec<String>) {
    SAVES_OUT.fetch_add(1, Ordering::Relaxed);
    if !state::send(app, &Command::SaveClip { seconds, request, monitors }) {
        save_answered();
        clip_failed(app, "The engine is restarting, so the clip wasn't saved. Try again in a moment.".into(), request);
    }
    // An update waits for the save.
    tray::refresh(app);
}

/// A clip save is out with the engine.
pub fn saving() -> bool {
    SAVES_OUT.load(Ordering::Relaxed) > 0
}

fn save_answered() {
    let _ = SAVES_OUT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
}

fn clip_failed(app: &AppHandle, message: String, request: u64) {
    crate::share::save_failed(request);
    if app.state::<Shared>().settings.lock().unwrap().sounds {
        cue::play(Cue::Failed);
    }
    let _ = app.emit("error", message);
}

/// Decides when a failure deserves a sound. It outlives any one engine, because a crash loop is
/// the case it most needs to catch.
#[derive(Default)]
struct Alarm {
    down_since: Option<Instant>,
    crashes: Vec<Instant>,
    alerted: bool,
}

impl Alarm {
    fn working(&mut self) {
        self.down_since = None;
        if self.crashes.is_empty() {
            self.alerted = false;
        }
    }

    fn down(&mut self) {
        self.down_since.get_or_insert_with(Instant::now);
    }

    /// Down, but for a reason that passes by itself (the lock screen, a UAC prompt, the monitor
    /// off), so the time spent like this doesn't count towards the alarm.
    fn paused(&mut self) {
        self.down_since = None;
    }

    fn crashed(&mut self) {
        self.down();
        self.crashes.push(Instant::now());
    }

    /// Engines dying one after another, as opposed to one restart that came back fine.
    fn looping(&mut self) -> bool {
        self.crashes.retain(|t| t.elapsed() < CRASH_WINDOW);
        self.crashes.len() >= CRASH_LIMIT
    }

    fn check(&mut self, app: &AppHandle) {
        let looping = self.looping();
        let long_down = self.down_since.is_some_and(|since| since.elapsed() >= ALERT_AFTER);
        if (long_down || looping) && !self.alerted {
            self.alerted = true;
            if app.state::<Shared>().settings.lock().unwrap().sounds {
                cue::play(Cue::Failed);
            }
        }
    }
}

pub fn start(app: AppHandle) {
    std::thread::Builder::new()
        .name("supervisor".into())
        .spawn(move || run(app))
        .expect("spawn supervisor");
}

/// This same executable, with no console window.
pub fn own_process() -> std::io::Result<Process> {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut command = Process::new(std::env::current_exe()?);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    Ok(command)
}

/// Makes `child` end when tape does, however tape ends: for the self-test and the share
/// conversion, which are only worth anything to this tape. Never the engine, which has to outlive
/// tape long enough to finish a recording. Best effort: a child that can't join just runs on.
#[cfg(windows)]
pub fn end_with_tape(child: &Child) {
    use std::os::windows::io::AsRawHandle;
    use std::sync::OnceLock;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    // One job for the life of the process. Its handle is never closed: Windows closes it when tape
    // exits or crashes, and that is what ends everything in it.
    static JOB: OnceLock<Option<usize>> = OnceLock::new();
    let job = JOB.get_or_init(|| unsafe {
        let job = CreateJobObjectW(None, windows::core::PCWSTR::null()).ok()?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let size = size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
        SetInformationJobObject(job, JobObjectExtendedLimitInformation, &limits as *const _ as *const _, size).ok()?;
        Some(job.0 as usize)
    });
    if let Some(job) = *job {
        unsafe {
            let _ = AssignProcessToJobObject(HANDLE(job as *mut _), HANDLE(child.as_raw_handle()));
        }
    }
}

#[cfg(not(windows))]
pub fn end_with_tape(_child: &Child) {}

fn spawn_engine(shared: &Shared) -> std::io::Result<Child> {
    let mut command = own_process()?;
    command.arg("--engine").arg(&shared.log_path).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    // Whose sounds to leave out of game audio: this process and everything it started, the
    // player's WebView2 processes among them.
    command.env("TAPE_APP_PID", std::process::id().to_string());
    command.spawn()
}

fn run(app: AppHandle) {
    let mut failures = 0usize;
    let mut alarm = Alarm::default();
    loop {
        let shared = app.state::<Shared>();
        if shared.quitting.load(Ordering::Relaxed) {
            shared.engine_stopped.store(true, Ordering::Relaxed);
            return;
        }
        let started = Instant::now();
        // For what this process has to say about the engine. Opened again for each one, since the
        // last may have started a new file.
        tape_engine::log::init(&shared.log_path);
        match spawn_engine(&shared) {
            Ok(child) => {
                shared.engine_pid.store(child.id(), Ordering::Relaxed);
                let reason = watch(&app, child, &mut alarm);
                shared.engine_pid.store(0, Ordering::Relaxed);
                if shared.quitting.load(Ordering::Relaxed) {
                    shared.engine_stopped.store(true, Ordering::Relaxed);
                    return;
                }
                *shared.engine_stdin.lock().unwrap() = None;
                if SAVES_OUT.swap(0, Ordering::Relaxed) > 0 {
                    crate::share::saves_lost();
                    clip_failed(&app, "The engine stopped before the clip was saved.".into(), 0);
                    tray::refresh(&app);
                }
                let mut health = shared.health.lock().unwrap();
                health.engine_restarts += 1;
                health.last_restart = Some(reason);
            }
            Err(e) => {
                let message = format!("couldn't start the engine: {e}");
                shared.health.lock().unwrap().last_restart = Some(message.clone());
                set_trouble(&app, &message);
            }
        }
        alarm.crashed();
        alarm.check(&app);
        if started.elapsed() >= STABLE {
            failures = 0;
        }
        std::thread::sleep(BACKOFF[failures.min(BACKOFF.len() - 1)]);
        failures += 1;
    }
}

/// Passes on each event in the engine's output until it ends or `each` returns false. A line that
/// isn't one is skipped, text or not: a driver's DLL can print to the same output.
fn read_events(mut output: impl BufRead, mut each: impl FnMut(Event) -> bool) {
    let mut line = Vec::new();
    loop {
        line.clear();
        if !output.read_until(b'\n', &mut line).is_ok_and(|read| read > 0) {
            return;
        }
        let Ok(text) = std::str::from_utf8(&line) else {
            tape_engine::log::line("skipped a line in the engine's output that isn't text");
            continue;
        };
        if let Ok(event) = serde_json::from_str::<Event>(text) {
            if !each(event) {
                return;
            }
        }
    }
}

/// Waits up to `limit` for the engine to exit by itself, calling `waiting` in between, then ends it.
/// It's gone either way when this returns. Its exit code, unless it had to be ended.
fn reap(child: &mut Child, limit: Duration, mut waiting: impl FnMut()) -> Option<i32> {
    let until = Instant::now() + limit;
    loop {
        waiting();
        if let Ok(Some(status)) = child.try_wait() {
            return status.code();
        }
        if Instant::now() >= until {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

/// Runs one engine until it dies or stops responding, and says why.
fn watch(app: &AppHandle, mut child: Child, alarm: &mut Alarm) -> String {
    let shared = app.state::<Shared>();
    let stdout = child.stdout.take().unwrap();

    let (tx, rx) = channel();
    std::thread::spawn(move || read_events(BufReader::new(stdout), |event| tx.send(event).is_ok()));

    // Bring the new engine up to where the last one was. The lock is held from before the settings
    // are read: a change made meanwhile is sent after these, and nothing reaches the engine before
    // its settings do.
    {
        let mut stdin = shared.engine_stdin.lock().unwrap();
        *stdin = child.stdin.take();
        let configure = state::for_engine(&shared.settings.lock().unwrap());
        state::write_command(&mut stdin, &configure);
        state::write_command(&mut stdin, &Command::Probe);
        if shared.recording_wanted.load(Ordering::Relaxed) {
            state::write_command(&mut stdin, &Command::StartRecording);
        }
    }

    let mut last_event = Instant::now();
    let mut last_loop = Instant::now();
    loop {
        alarm.check(app);
        let event = rx.recv_timeout(Duration::from_secs(1));
        if last_loop.elapsed() >= SLEPT {
            last_event = Instant::now();
        }
        last_loop = Instant::now();
        match event {
            Ok(event) => {
                handle(app, event, alarm);
                // After, not before: time spent in there isn't the engine's silence.
                last_event = Instant::now();
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                // Its output closed, which it normally does by exiting. One that hasn't would never
                // be heard from again.
                let code = reap(&mut child, EXIT_LIMIT, || {});
                remove_empty_recording(&shared);
                set_trouble(app, "The engine stopped, restarting it");
                return match code {
                    Some(code) => format!("the engine crashed (0x{code:08X})"),
                    None => "the engine crashed".into(),
                };
            }
        }
        if shared.quitting.load(Ordering::Relaxed) {
            finish(&shared, &mut child);
            return String::new();
        }
        if last_event.elapsed() >= SILENCE_LIMIT {
            // Stuck inside a driver call, which nothing in that process can get out of.
            let _ = child.kill();
            let _ = child.wait();
            remove_empty_recording(&shared);
            set_trouble(app, "The engine stopped responding, restarting it");
            return "the engine stopped responding".into();
        }
    }
}

/// A crash in a recording's first seconds leaves a file with a header and no video in it.
fn remove_empty_recording(shared: &Shared) {
    let path = shared.status.lock().unwrap().recording_path.clone();
    let Some(path) = path else { return };
    if std::fs::metadata(&path).is_ok_and(|m| m.len() < EMPTY_RECORDING_BYTES) {
        let _ = std::fs::remove_file(&path);
    }
}

fn set_trouble(app: &AppHandle, problem: &str) {
    let shared = app.state::<Shared>();
    {
        let mut health = shared.health.lock().unwrap();
        health.light = Light::Trouble;
        health.problem = Some(problem.to_string());
    }
    // The buffer died with the engine, so nothing it last reported is true any more.
    let settings = shared.settings.lock().unwrap().clone();
    *shared.status.lock().unwrap() =
        Status { replay_on: settings.replay, replay_target: settings.replay_seconds, ..Status::default() };
    tray::refresh(app);
    let _ = app.emit("changed", ());
}

/// Lets a shutting-down engine finish its file. The supervisor is its only owner by now.
/// Closing its input tells it to stop even if the Shutdown command never got there. It's really gone
/// after this, so its exe can be replaced.
fn finish(shared: &Shared, child: &mut Child) {
    reap(child, FINISH_LIMIT, || {
        // Not waited for: a command stuck on its way to a hung engine holds this until the engine
        // is ended.
        if let Ok(mut stdin) = shared.engine_stdin.try_lock() {
            *stdin = None;
        }
    });
}

fn handle(app: &AppHandle, event: Event, alarm: &mut Alarm) {
    let shared = app.state::<Shared>();
    let sounds = shared.settings.lock().unwrap().sounds;
    match event {
        Event::Status { status } => {
            let wants_video = status.replay_on || status.recording;
            // A problem with video running means capture is down and the encoder is repeating
            // the last image, which from where the user sits isn't working either.
            let working = status.video.running && status.video.problem.is_none();
            let audio_problem = [&status.system, &status.mic]
                .into_iter()
                .flatten()
                .find_map(|a| a.problem.clone());

            let health = {
                let mut health = shared.health.lock().unwrap();
                let before = (health.light, health.problem.clone());
                if wants_video && !working {
                    health.light = Light::Trouble;
                    // Each new engine starts out "starting capture", which in a crash loop is all
                    // anyone would ever see.
                    let starting = if alarm.looping() { "The engine keeps crashing" } else { "Starting capture" };
                    health.problem = Some(status.video.problem.clone().unwrap_or_else(|| starting.into()));
                    if status.video.transient {
                        alarm.paused();
                    } else {
                        alarm.down();
                    }
                } else {
                    alarm.working();
                    health.problem = audio_problem;
                    health.light = if status.recording {
                        Light::Recording
                    } else if status.replay_on {
                        Light::Replay
                    } else {
                        Light::Idle
                    };
                }
                (before != (health.light, health.problem.clone())).then(|| health.clone())
            };
            let before = std::mem::replace(&mut *shared.status.lock().unwrap(), *status.clone());
            // Whether a recording is being written or finished decides if an update can go ahead.
            let busy = |s: &Status| s.recording || !s.finishing.is_empty();
            if health.is_some() || busy(&before) != busy(&status) {
                tray::refresh(app);
            }
            if health.is_some() {
                let _ = app.emit("changed", ());
            }
            let _ = app.emit("status", &*status);
        }
        Event::Probe { probe } => {
            *shared.probe.lock().unwrap() = *probe;
            let _ = app.emit("changed", ());
        }
        Event::Saved { kind, path, request, part, extra, .. } => {
            // A part split off by a parameter change: the recording itself goes on. Another
            // monitor's clip from the same save: that save has its own answer and sound.
            if sounds && !part && !extra {
                cue::play(if kind == SavedKind::Clip { Cue::ClipSaved } else { Cue::RecordingStopped });
            }
            // The gallery reloads on this, and the status that says it's finished is up to half a
            // second away. Until then the file would count as still being written.
            {
                let mut status = shared.status.lock().unwrap();
                let saved = |p: &String| same_path(Path::new(p), Path::new(&path));
                if status.recording_path.as_ref().is_some_and(saved) {
                    status.recording_path = None;
                }
                status.finishing.retain(|p| !saved(p));
            }
            let _ = app.emit("saved", &path);
            let _ = app.emit("changed", ());
            if kind == SavedKind::Clip && !extra {
                save_answered();
                crate::share::clip_saved(app, request, path);
            }
            tray::refresh(app);
        }
        Event::Marked { seconds } => {
            if sounds {
                cue::play(if seconds.is_some() { Cue::Marker } else { Cue::Nothing });
            }
            let _ = app.emit("marked", seconds);
        }
        Event::Error { message, clip, stopped, request } => {
            crate::share::save_failed(request);
            if clip {
                save_answered();
                tray::refresh(app);
                if sounds {
                    cue::play(Cue::Failed);
                }
            }
            if stopped {
                // The engine stopped the recording itself.
                shared.recording_wanted.store(false, Ordering::Relaxed);
            }
            let _ = app.emit("error", message);
        }
    }
}

/// `shutdown`, then waits until the engine has really gone, for when its exe is about to be replaced.
pub fn stop_engine(app: &AppHandle) {
    shutdown(app);
    let shared = app.state::<Shared>();
    let until = Instant::now() + ENGINE_STOP_LIMIT;
    while Instant::now() < until && !shared.engine_stopped.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn shutdown(app: &AppHandle) {
    let shared = app.state::<Shared>();
    shared.quitting.store(true, Ordering::Relaxed);
    state::send(app, &Command::Shutdown);
    // Time for a recording to be finished off before the process goes. The engine sends no status
    // after Shutdown, so "finished" is its Saved event (which clears the path) or its exit.
    let until = Instant::now() + Duration::from_millis(1500);
    let writing = || {
        let status = shared.status.lock().unwrap();
        status.recording && status.recording_path.is_some() && !shared.engine_stopped.load(Ordering::Relaxed)
    };
    while Instant::now() < until && writing() {
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_that_is_not_an_event_does_not_end_the_reading() {
        let mut output = b"driver says hi\n\xff\xfe\x00\n".to_vec();
        output.extend_from_slice(b"{\"evt\":\"marked\",\"seconds\":1.5}\r\n\n{\"evt\":\"marked\",\"seconds\":null}");
        let mut seen = Vec::new();
        read_events(&output[..], |event| {
            if let Event::Marked { seconds } = event {
                seen.push(seconds);
            }
            true
        });
        assert_eq!(seen, [Some(1.5), None]);
    }

    #[test]
    fn reading_ends_when_nobody_wants_more() {
        let line = "{\"evt\":\"marked\",\"seconds\":null}\n";
        let mut seen = 0;
        read_events(line.repeat(3).as_bytes(), |_| {
            seen += 1;
            false
        });
        assert_eq!(seen, 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_process_that_will_not_exit_is_ended() {
        let mut child = Process::new("sleep").arg("60").spawn().unwrap();
        let began = Instant::now();
        assert_eq!(reap(&mut child, Duration::from_millis(100), || {}), None);
        assert!(began.elapsed() < Duration::from_secs(10));
        let mut child = Process::new("sh").args(["-c", "exit 3"]).spawn().unwrap();
        assert_eq!(reap(&mut child, Duration::from_secs(10), || {}), Some(3));
    }
}
