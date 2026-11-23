//! Settings > Test performance: runs a GPU load (`tape --gpu-load`, a process of its own) with
//! replay off, then on the main monitor, then with each other monitor added, and reports what each
//! step cost the load and whether capture kept up. The steps go to the engine as settings of their
//! own; the saved settings never change, and are sent again when the test ends.

use std::io::{BufRead, BufReader};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;
use tape_core::ipc::{MonitorReplay, Status};
use tape_core::perf::{self, Capture, LoadResult, Step};
use tape_core::settings::{Settings, MAX_REPLAY_MONITORS};
use tauri::{AppHandle, Emitter, Manager};

use crate::commands::main_monitor;
use crate::state::{self, Shared};
use crate::supervisor;

/// How long the load runs in each step.
const MEASURE: Duration = Duration::from_secs(8);
/// After capture is running, before measuring: the encoder and the clocks settle.
const SETTLE: Duration = Duration::from_secs(2);
/// Longest a step waits for every monitor's capture to start.
const START_LIMIT: Duration = Duration::from_secs(15);
/// The load's own limit, past `MEASURE`: sizing the load and starting the process.
const LOAD_SLACK: Duration = Duration::from_secs(40);

static RUNNING: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Progress {
    /// What's happening, for the dialog while it runs.
    text: String,
    /// The finished report, once it's done.
    report: Option<String>,
}

fn tell(app: &AppHandle, text: String, report: Option<String>) {
    let _ = app.emit("perftest", Progress { text, report });
}

#[tauri::command]
pub fn perf_test(app: AppHandle) {
    let recording = app.state::<Shared>().status.lock().unwrap().recording;
    if recording {
        tell(&app, String::new(), Some("Stop the recording first: the test turns replay off and on, which a recording would be split by.".into()));
        return;
    }
    if RUNNING.swap(true, Ordering::Relaxed) {
        return;
    }
    std::thread::spawn(move || {
        let report = run(&app);
        // Back to the saved settings, whatever happened.
        let settings = app.state::<Shared>().settings.lock().unwrap().clone();
        state::send(&app, &state::for_engine(&settings));
        RUNNING.store(false, Ordering::Relaxed);
        tell(&app, String::new(), Some(report));
    });
}

/// The steps: replay off, the main monitor, then one more monitor at a time, those already kept
/// first.
fn steps(settings: &Settings, main: &str, monitors: &[(String, String)]) -> Vec<(String, Settings)> {
    let mut off = settings.clone();
    off.replay = false;
    let mut out = vec![("Replay off".to_string(), off)];
    let mut on = settings.clone();
    on.replay = true;
    on.replay_monitors.clear();
    out.push(("Main monitor".to_string(), on.clone()));
    let mut others: Vec<&(String, String)> = monitors.iter().filter(|(id, _)| id != main).collect();
    others.sort_by_key(|(id, _)| !settings.replay_monitors.contains(id));
    for (id, name) in others.into_iter().take(MAX_REPLAY_MONITORS) {
        on.replay_monitors.push(id.clone());
        out.push((format!("+ {name}"), on.clone()));
    }
    out
}

fn run(app: &AppHandle) -> String {
    let shared = app.state::<Shared>();
    let settings = shared.settings.lock().unwrap().clone();
    let probe = shared.probe.lock().unwrap().clone();
    let main = main_monitor(&settings, &probe);
    let monitors: Vec<(String, String)> = probe.monitors.iter().map(|m| (m.id.clone(), m.name.clone())).collect();
    let restarts = shared.health.lock().unwrap().engine_restarts;
    let plan = steps(&settings, &main, &monitors);
    let mut done = Vec::new();
    let mut loops = None;
    for (i, (name, step)) in plan.iter().enumerate() {
        tell(app, format!("Step {} of {}: {name}. About {} s left.", i + 1, plan.len(), (plan.len() - i) * 12), None);
        state::send(app, &state::for_engine(step));
        let expected = if step.replay { 1 + step.replay_monitors.iter().filter(|id| **id != main).count() } else { 0 };
        let started = wait_for_capture(&shared, step.replay, expected);
        std::thread::sleep(SETTLE);
        let before = fresh_status(&shared);
        let load = run_load(app, loops);
        let after = fresh_status(&shared);
        if let Ok(result) = &load {
            loops = Some(result.loops);
        }
        let mut capture = captured(&before, &after);
        if step.replay && !started {
            capture.iter_mut().for_each(|c| c.name += " (didn't start)");
        }
        done.push(Step { name: name.clone(), load, capture });
        if shared.health.lock().unwrap().engine_restarts != restarts {
            done.push(Step { name: "Stopped".into(), load: Err("the engine restarted during the test, so the rest wasn't run".into()), capture: vec![] });
            break;
        }
    }
    let intro = format!(
        "tape {} performance test\n{}{}\nCapture: {} fps, {:?}, {} Mbps, {}",
        env!("CARGO_PKG_VERSION"),
        probe.gpu,
        if probe.driver.is_empty() { String::new() } else { format!(", driver {}", probe.driver) },
        settings.fps,
        settings.codec,
        settings.bitrate_mbps,
        if settings.resolution == 0 { "each monitor's own size".to_string() } else { format!("{}p", settings.resolution) },
    );
    perf::report(&intro, settings.fps, &done)
}

/// Waits until the engine reports every monitor of the step capturing, or replay off.
fn wait_for_capture(shared: &Shared, replay: bool, expected: usize) -> bool {
    let until = Instant::now() + START_LIMIT;
    while Instant::now() < until {
        let status = shared.status.lock().unwrap().clone();
        let ready = if replay {
            status.replay_on && status.monitors.len() == expected && status.monitors.iter().all(|m| m.running && m.problem.is_none())
        } else {
            !status.replay_on && !status.video.running
        };
        if ready {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// The next status the engine sends, and when it came, so frame counts can be turned into rates.
fn fresh_status(shared: &Shared) -> (Instant, Status) {
    let last = shared.status.lock().unwrap().clone();
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        let now = shared.status.lock().unwrap().clone();
        if now != last {
            return (Instant::now(), now);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    (Instant::now(), last)
}

/// Each monitor's capture between two statuses.
fn captured((t0, before): &(Instant, Status), (t1, after): &(Instant, Status)) -> Vec<Capture> {
    let seconds = t1.duration_since(*t0).as_secs_f64().max(0.001);
    let earlier = |m: &MonitorReplay| before.monitors.iter().find(|b| b.id == m.id).cloned().unwrap_or_default();
    if !after.replay_on {
        return Vec::new();
    }
    after
        .monitors
        .iter()
        .map(|m| {
            let b = earlier(m);
            Capture {
                name: m.name.clone(),
                fps: m.frames.saturating_sub(b.frames) as f64 / seconds,
                dropped: m.dropped.saturating_sub(b.dropped),
                late: m.late.saturating_sub(b.late),
            }
        })
        .collect()
}

/// One run of the load. `loops` from the first run keeps every step's load the same.
fn run_load(app: &AppHandle, loops: Option<u32>) -> Result<LoadResult, String> {
    let shared = app.state::<Shared>();
    let mut process = supervisor::own_process().map_err(|e| e.to_string())?;
    process.arg("--gpu-load").arg(MEASURE.as_secs().to_string());
    if let Some(loops) = loops {
        process.arg("--loops").arg(loops.to_string());
    }
    let pid = shared.engine_pid.load(Ordering::Relaxed);
    if pid != 0 {
        process.arg("--pid").arg(pid.to_string());
    }
    let mut child = process.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| format!("couldn't start the load: {e}"))?;
    supervisor::end_with_tape(&child);
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let line = BufReader::new(stdout).lines().map_while(Result::ok).last();
        let _ = tx.send(line);
    });
    let line = match rx.recv_timeout(MEASURE + LOAD_SLACK) {
        Ok(line) => line,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err("the load stopped responding".into());
        }
    };
    let status = child.wait().map_err(|e| e.to_string())?;
    let value: serde_json::Value = line.and_then(|l| serde_json::from_str(&l).ok()).ok_or_else(|| format!("the load crashed ({status})"))?;
    if let Some(error) = value.get("error").and_then(|e| e.as_str()) {
        return Err(error.to_string());
    }
    serde_json::from_value(value["done"].clone()).map_err(|e| format!("the load's answer didn't read: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_add_one_monitor_at_a_time_kept_ones_first_and_never_the_main_one() {
        let settings = Settings { replay: false, replay_monitors: vec!["C".into()], ..Default::default() };
        let monitors: Vec<(String, String)> = ["A", "B", "C"].iter().enumerate().map(|(i, id)| (id.to_string(), format!("Monitor {}", i + 1))).collect();
        let plan = steps(&settings, "A", &monitors);
        let names: Vec<&str> = plan.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["Replay off", "Main monitor", "+ Monitor 3", "+ Monitor 2"]);
        assert!(!plan[0].1.replay && plan[1].1.replay && plan[1].1.replay_monitors.is_empty());
        assert_eq!(plan[3].1.replay_monitors, ["C", "B"]);
    }

    #[test]
    fn capture_rates_come_from_the_frames_between_two_statuses() {
        let t0 = Instant::now();
        let monitor = |frames, dropped| MonitorReplay { id: "A".into(), name: "Monitor 1".into(), frames, dropped, ..Default::default() };
        let before = Status { replay_on: true, monitors: vec![monitor(100, 1)], ..Default::default() };
        let after = Status { replay_on: true, monitors: vec![monitor(580, 3)], ..Default::default() };
        let c = captured(&(t0, before), &(t0 + Duration::from_secs(8), after));
        assert_eq!(c.len(), 1);
        assert!((c[0].fps - 60.0).abs() < 1e-9 && c[0].dropped == 2);
    }
}
