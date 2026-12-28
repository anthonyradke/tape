//! What the window and the tray can do.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde::Serialize;
use tape_core::ipc::{Command, Probe, Status};
use tape_core::settings::Settings;
use tauri::ipc::{InvokeBody, Request};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_dialog::DialogExt;

use crate::cue::{self, Cue};
use crate::hotkeys;
use crate::state::{self, Health, Shared};
use crate::{overlay, supervisor, tray};

/// Set by CI to run app/ui/uitest.js in a real WebView2. See the workflow.
const UI_TEST: &str = "TAPE_UI_TEST";
/// It normally takes about 20 seconds.
const SELF_TEST_LIMIT: Duration = Duration::from_secs(90);

pub(crate) const MAX_THUMBNAIL: usize = 2 << 20;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    settings: Settings,
    status: Status,
    probe: Probe,
    health: Health,
    hotkey_errors: Vec<String>,
    folder: String,
    autostart: bool,
    overlay_running: bool,
    replay_ram: u64,
    version: &'static str,
    log_path: String,
    self_test: Option<String>,
    ui_test: bool,
}

pub(crate) fn is_mp4(path: &Path) -> bool {
    path.extension().is_some_and(|x| x.eq_ignore_ascii_case("mp4"))
}

/// 64-bit FNV-1a. Spelled out rather than std's hasher, whose output may change with any Rust
/// release: these keys name files on disk and links on the share server.
fn fnv1a(parts: &[&[u8]]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in parts.iter().flat_map(|p| p.iter()) {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

pub(crate) fn thumbnail_key(path: &Path, bytes: u64, modified: u64) -> String {
    let key = fnv1a(&[path.as_os_str().as_encoded_bytes(), &[0], &bytes.to_le_bytes(), &modified.to_le_bytes()]);
    format!("{key:016x}")
}

/// Each thumbnail is called <key>_<duration in ms>.jpg. Renaming or sharing a single
/// clip can stop at the matching file without building an index of the whole gallery.
fn images<'a>(dir: &Path, wanted: Option<&'a str>) -> impl Iterator<Item = (String, (PathBuf, f64))> + 'a {
    std::fs::read_dir(dir).into_iter().flatten().flatten().filter_map(move |entry| {
        let name = entry.file_name();
        let (key, millis) = name.to_str()?.strip_suffix(".jpg")?.split_once('_')?;
        if wanted.is_some_and(|s| s != key) || !entry.file_type().ok()?.is_file() {
            return None;
        }
        Some((key.to_owned(), (entry.path(), millis.parse::<u64>().ok()? as f64 / 1000.0)))
    })
}

pub(crate) fn thumbnails(dir: &Path) -> HashMap<String, (PathBuf, f64)> {
    images(dir, None).collect()
}

pub(crate) fn thumbnail(dir: &Path, key: &str) -> Option<(PathBuf, f64)> {
    images(dir, Some(key)).next().map(|(_, image)| image)
}

/// The key the gallery gives a file, which the share server keeps to match links to clips.
pub(crate) fn clip_key(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64;
    Some(thumbnail_key(path, meta.len(), modified))
}

/// Lets the player and thumbnails read these, and nothing else on disk.
pub fn allow_media(app: &AppHandle) {
    let shared = app.state::<Shared>();
    let scope = app.asset_protocol_scope();
    for dir in [shared.folder(), shared.thumbnails.clone()] {
        let _ = std::fs::create_dir_all(&dir);
        let _ = scope.allow_directory(&dir, true);
    }
}

/// The WebView supplies both parts of the filename. Only accept a clip key and a duration.
fn thumbnail_data(key: &str, millis: &str, body: &InvokeBody) -> Option<(String, Vec<u8>)> {
    if key.len() != 16 || !key.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let millis = millis.parse::<u64>().ok()?;
    let jpeg = match body {
        InvokeBody::Raw(bytes) if !bytes.is_empty() && bytes.len() <= MAX_THUMBNAIL => bytes.clone(),
        // Tauri's postMessage fallback serializes the buffer as an array.
        InvokeBody::Json(serde_json::Value::Array(items)) if !items.is_empty() && items.len() <= MAX_THUMBNAIL => {
            items.iter().map(|v| u8::try_from(v.as_u64()?).ok()).collect::<Option<Vec<_>>>()?
        }
        _ => return None,
    };
    Some((format!("{key}_{millis}.jpg"), jpeg))
}

#[tauri::command]
pub async fn save_thumb(app: AppHandle, request: Request<'_>) -> Result<Option<String>, String> {
    let header = |name: &str| request.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or_default();
    let Some((name, jpeg)) = thumbnail_data(header("x-tape-key"), header("x-tape-ms"), request.body()) else {
        return Ok(None);
    };
    let path = app.state::<Shared>().thumbnails.join(name);
    tauri::async_runtime::spawn_blocking(move || {
        std::fs::write(&path, jpeg).ok()?;
        Some(path.display().to_string())
    })
    .await
    .map_err(|e| e.to_string())
}

/// Each look walks every process, and the view is asked for on every change.
const OVERLAY_CHECK_EVERY: Duration = Duration::from_secs(30);

fn overlay_running() -> bool {
    static LAST: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap();
    match *last {
        Some((at, running)) if at.elapsed() < OVERLAY_CHECK_EVERY => running,
        _ => {
            let running = nvidia_overlay_running();
            *last = Some((Instant::now(), running));
            running
        }
    }
}

/// The NVIDIA overlay holds the same default keys, and its replay costs what tape is here to save.
#[cfg(windows)]
fn nvidia_overlay_running() -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return false };
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut found = false;
        let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
        while more {
            let end = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(0);
            let name = String::from_utf16_lossy(&entry.szExeFile[..end]).to_lowercase();
            if name == "nvidia overlay.exe" || name == "nvsphelper64.exe" {
                found = true;
                break;
            }
            more = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
        found
    }
}

#[cfg(not(windows))]
fn nvidia_overlay_running() -> bool {
    false
}

#[tauri::command]
pub fn view(app: AppHandle) -> View {
    hotkeys::retry(&app);
    let shared = app.state::<Shared>();
    let settings = shared.settings.lock().unwrap().clone();
    let folder = shared.folder();
    // Each lock on its own: a guard taken inside the struct expression lives to the end of the
    // statement, so every one would be held through the autostart and process checks below.
    let probe = shared.probe.lock().unwrap().clone();
    let status = shared.status.lock().unwrap().clone();
    let health = shared.health.lock().unwrap().clone();
    let hotkey_errors = shared.hotkey_errors.lock().unwrap().clone();
    let self_test = shared.self_test.lock().unwrap().clone();
    let view = View {
        replay_ram: settings.replay_ram_total(&main_monitor(&settings, &probe)),
        status,
        probe,
        health,
        hotkey_errors,
        folder: folder.display().to_string(),
        autostart: app.autolaunch().is_enabled().unwrap_or(false),
        overlay_running: overlay_running(),
        version: env!("CARGO_PKG_VERSION"),
        log_path: shared.log_path.display().to_string(),
        self_test,
        ui_test: std::env::var_os(UI_TEST).is_some(),
        settings,
    };
    view
}

#[tauri::command]
pub fn save_settings(app: AppHandle, settings: Settings) -> View {
    let shared = app.state::<Shared>();
    let settings = settings.normalized();
    let (keys_changed, folder_changed) = {
        // Read credentials and their usage generation under the same lock as server().
        let mut old = shared.settings.lock().unwrap();
        let changes = (old.hotkeys != settings.hotkeys, old.folder != settings.folder);
        if old.share_server != settings.share_server || old.share_key != settings.share_key {
            crate::share::forget(&app);
        }
        *old = settings.clone();
        changes
    };
    shared.persist();
    state::send(&app, &state::for_engine(&settings));
    if keys_changed {
        hotkeys::register(&app);
    }
    if folder_changed {
        allow_media(&app);
    }
    let _ = app.emit("changed", ());
    tray::refresh(&app);
    view(app)
}

/// The main monitor's output id as the probe lists it: the chosen one while it's connected, else
/// the primary, which is what capture falls back to. The engine works it out the same way.
pub fn main_monitor(settings: &Settings, probe: &Probe) -> String {
    let chosen = probe.monitors.iter().find(|m| !settings.monitor.is_empty() && m.id == settings.monitor);
    let found = chosen.or_else(|| probe.monitors.iter().find(|m| m.primary)).or(probe.monitors.first());
    found.map_or_else(|| settings.monitor.clone(), |m| m.id.clone())
}

/// Which monitors to save from, from the settings: the ones picked in the overlay or Settings,
/// or every one kept for replay when `all`. Empty for the main monitor alone.
fn monitors_to_save(app: &AppHandle, all: bool) -> Vec<String> {
    let shared = app.state::<Shared>();
    let settings = shared.settings.lock().unwrap().clone();
    if settings.replay_monitors.is_empty() {
        return Vec::new();
    }
    let main = main_monitor(&settings, &shared.probe.lock().unwrap());
    if all {
        settings.kept_monitors(&main)
    } else {
        settings.save_from(&main)
    }
}

pub fn do_save_clip(app: &AppHandle) {
    crate::supervisor::save_clip(app, None, 0, monitors_to_save(app, false));
}

/// Only the last `short_clip_seconds`, through the same save as the full one.
pub fn do_save_short_clip(app: &AppHandle) {
    let seconds = app.state::<Shared>().settings.lock().unwrap().short_clip_seconds;
    crate::supervisor::save_clip(app, Some(seconds), 0, monitors_to_save(app, false));
}

/// A clip from every monitor kept for replay, whatever is picked.
pub fn do_save_all_monitors(app: &AppHandle) {
    crate::supervisor::save_clip(app, None, 0, monitors_to_save(app, true));
}

/// A clip from that monitor alone. One not kept for replay fails out loud, as a save does.
pub fn do_save_monitor(app: &AppHandle, id: String) {
    crate::supervisor::save_clip(app, None, 0, vec![id]);
}

pub fn do_toggle_recording(app: &AppHandle) {
    let shared = app.state::<Shared>();
    let sounds = shared.settings.lock().unwrap().sounds;
    let was_on = shared.recording_wanted.fetch_xor(true, Ordering::Relaxed);
    if was_on {
        state::send(app, &Command::StopRecording);
    } else {
        state::send(app, &Command::StartRecording);
        if sounds {
            cue::play(Cue::RecordingStarted);
        }
    }
    tray::refresh(app);
    let _ = app.emit("changed", ());
}

/// Only does something while recording. The engine answers with `Marked`, and the cue plays then.
pub fn do_add_marker(app: &AppHandle) {
    state::send(app, &Command::AddMarker);
}

pub fn do_toggle_replay(app: &AppHandle) {
    let shared = app.state::<Shared>();
    let on = {
        let mut settings = shared.settings.lock().unwrap();
        settings.replay = !settings.replay;
        settings.replay
    };
    shared.persist();
    state::send(app, &Command::SetReplay { on });
    tray::refresh(app);
    let _ = app.emit("changed", ());
}

pub fn reveal_folder(app: &AppHandle) {
    let folder = app.state::<Shared>().folder();
    let _ = std::fs::create_dir_all(&folder);
    open_path(&folder);
}

#[cfg(windows)]
fn open_path(path: &Path) {
    let _ = std::process::Command::new("explorer").arg(path).spawn();
}

#[cfg(not(windows))]
fn open_path(path: &Path) {
    let _ = std::process::Command::new("xdg-open").arg(path).spawn();
}

#[tauri::command]
pub fn save_clip(app: AppHandle) {
    do_save_clip(&app);
}

#[tauri::command]
pub fn save_short_clip(app: AppHandle) {
    do_save_short_clip(&app);
}

#[tauri::command]
pub fn toggle_recording(app: AppHandle) {
    do_toggle_recording(&app);
}

#[tauri::command]
pub fn toggle_replay(app: AppHandle) {
    do_toggle_replay(&app);
}

#[tauri::command]
pub fn open_folder(app: AppHandle) {
    reveal_folder(&app);
}

/// Only videos in the clips folder or a game folder directly under it. The path comes from the
/// webview, so every part after the folder has to be a plain name: no "..", no root, no drive.
/// A ':' would name an alternate stream of some other file, so it's out too.
pub(crate) fn within(folder: &Path, path: &Path) -> bool {
    let Ok(rest) = path.strip_prefix(folder) else { return false };
    let parts: Vec<Component> = rest.components().collect();
    let plain = |c: &Component| matches!(c, Component::Normal(name) if !name.to_string_lossy().contains(':'));
    (1..=2).contains(&parts.len()) && parts.iter().all(plain) && is_mp4(path)
}

/// A video file in the clips folder (see `within`), as a path to use.
pub(crate) fn clip_file(app: &AppHandle, path: &str) -> Option<PathBuf> {
    let path = PathBuf::from(path);
    (within(&app.state::<Shared>().folder(), &path) && path.is_file()).then_some(path)
}

#[tauri::command]
pub fn open_file(app: AppHandle, path: String) {
    if let Some(path) = clip_file(&app, &path) {
        open_path(&path);
    }
}

#[tauri::command]
pub fn reveal_file(app: AppHandle, path: String) {
    let Some(file) = clip_file(&app, &path) else { return };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // raw_arg: explorer wants /select,"path" as one argument with the quotes inside it. Windows
        // names can't hold a quote, so one here could only be closing ours early.
        if path.contains('"') {
            return;
        }
        let _ = std::process::Command::new("explorer").raw_arg(format!("/select,\"{}\"", file.display())).spawn();
    }
    #[cfg(not(windows))]
    open_path(file.parent().unwrap_or(Path::new(".")));
}

#[tauri::command]
pub fn hide_overlay(app: AppHandle) {
    overlay::hide(&app);
}

#[tauri::command]
pub fn overlay_player(app: AppHandle, open: bool) {
    overlay::set_player(&app, open);
}

/// Async because making a window from a synchronous command deadlocks on Windows.
#[tauri::command]
pub async fn open_main(app: AppHandle) {
    overlay::hide(&app);
    crate::show_window(&app);
}

/// Opens or closes the overlay as the hotkey would, and says what happened. Async for the same
/// reason as `open_main`.
#[tauri::command]
pub async fn ui_test_overlay(app: AppHandle) -> Option<(bool, bool, bool, bool)> {
    std::env::var_os(UI_TEST)?;
    overlay::toggle(&app);
    std::thread::sleep(Duration::from_millis(1500));
    Some(overlay::state(&app))
}

/// Ends a run started with the UI test variable set, which holds where to write the results.
#[tauri::command]
pub fn ui_test_done(app: AppHandle, report: String) {
    let Some(path) = std::env::var_os(UI_TEST) else { return };
    let _ = std::fs::write(path, report);
    supervisor::shutdown(&app);
    app.exit(0);
}

#[tauri::command]
pub fn open_log(app: AppHandle) {
    open_path(&app.state::<Shared>().log_path);
}

/// Async so the dialog runs off the main thread, which it would otherwise deadlock.
#[tauri::command]
pub async fn pick_folder(app: AppHandle) -> Option<String> {
    app.dialog().file().blocking_pick_folder().map(|f| f.to_string())
}

/// One at a time: two would fight over the same report file and the same GPU.
static SELF_TEST_RUNNING: AtomicBool = AtomicBool::new(false);

#[tauri::command]
pub fn self_test(app: AppHandle) {
    if SELF_TEST_RUNNING.swap(true, Ordering::Relaxed) {
        return;
    }
    *app.state::<Shared>().self_test.lock().unwrap() = None;
    std::thread::spawn(move || {
        let shared = app.state::<Shared>();
        let report = run_self_test(&shared);
        *shared.self_test.lock().unwrap() = Some(report.clone());
        SELF_TEST_RUNNING.store(false, Ordering::Relaxed);
        let _ = app.emit("selftest", report);
    });
}

/// In a process of its own, so a crash in a driver can't take replay down with it. Replay keeps
/// running throughout, so the report ends with how it's doing, which the test itself can't see.
fn run_self_test(shared: &Shared) -> String {
    let file = std::env::temp_dir().join("tape-self-test.txt");
    let _ = std::fs::remove_file(&file);
    let started = supervisor::own_process().and_then(|mut process| {
        process.arg("--self-test").arg(&file).arg(&shared.settings_path);
        process.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
    });
    let mut child = match started {
        Ok(child) => child,
        Err(e) => return format!("Couldn't start the self-test: {e}"),
    };
    supervisor::end_with_tape(&child);
    let began = Instant::now();
    let finished = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if began.elapsed() < SELF_TEST_LIMIT => std::thread::sleep(Duration::from_millis(100)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return format!("The self-test hung and was stopped after {} s.", SELF_TEST_LIMIT.as_secs());
            }
        }
    };
    let report = match std::fs::read_to_string(&file) {
        Ok(report) if finished.success() => report,
        _ => return format!("The self-test crashed before finishing ({finished})."),
    };
    let video = shared.status.lock().unwrap().video.clone();
    let live = if video.running {
        format!("{}, {:.0} fps, {} dropped, last frame {:.1} ms", video.method, video.fps, video.dropped, video.encode_ms)
    } else {
        "not running".to_string()
    };
    format!("{report}\nLive replay\n  {live}\n")
}

#[tauri::command]
pub fn set_autostart(app: AppHandle, enabled: bool) -> bool {
    let launcher = app.autolaunch();
    let _ = if enabled { launcher.enable() } else { launcher.disable() };
    launcher.is_enabled().unwrap_or(false)
}

#[tauri::command]
pub fn pause_hotkeys(app: AppHandle) {
    hotkeys::pause(&app);
}

#[tauri::command]
pub fn resume_hotkeys(app: AppHandle) {
    hotkeys::register(&app);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn within_takes_videos_in_the_folder_and_one_level_down() {
        let folder = std::env::temp_dir().join("Tape");
        assert!(within(&folder, &folder.join("a.mp4")));
        assert!(within(&folder, &folder.join("Fortnite").join("a.DVR.MP4")));
        assert!(!within(&folder, &folder.join("a.exe")));
        assert!(!within(&folder, &folder.join("one").join("two").join("a.mp4")));
        assert!(!within(&folder, &folder));
        assert!(!within(&folder, &folder.with_file_name("Other").join("a.mp4")));
    }

    #[test]
    fn binary_thumbnail_and_fallback_use_the_same_bounded_cache_name() {
        let key = "0123456789abcdef";
        let raw = InvokeBody::Raw(vec![255, 216, 0, 255, 217]);
        let json = InvokeBody::Json(serde_json::json!([255, 216, 0, 255, 217]));
        let saved = thumbnail_data(key, "1432", &raw).unwrap();
        assert_eq!(saved.0, "0123456789abcdef_1432.jpg");
        assert_eq!(saved, thumbnail_data(key, "1432", &json).unwrap());
        assert!(thumbnail_data("../name", "0", &raw).is_none());
        assert!(thumbnail_data(key, "0/file", &raw).is_none());
        assert!(thumbnail_data(key, "0", &InvokeBody::Json(serde_json::json!([256]))).is_none());
        assert!(thumbnail_data(key, "0", &InvokeBody::Raw(vec![0; MAX_THUMBNAIL + 1])).is_none());
    }

    #[test]
    fn keys_are_fnv1a() {
        // The published test vectors.
        assert_eq!(fnv1a(&[]), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(&[b"a"]), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a(&[b"fo", b"obar"]), 0x8594_4171_f739_67e8);
        let key = thumbnail_key(Path::new("clip.mp4"), 1, 2);
        assert_eq!(key.len(), 16);
        assert_eq!(key, thumbnail_key(Path::new("clip.mp4"), 1, 2));
        assert_ne!(key, thumbnail_key(Path::new("clip.mp4"), 1, 3));
        assert_ne!(key, thumbnail_key(Path::new("clip2.mp4"), 1, 2));
    }

    #[test]
    fn within_refuses_climbing_out() {
        let folder = std::env::temp_dir().join("Tape");
        // The grandparent of this is the folder, which the old parent check let through.
        assert!(!within(&folder, &folder.join("..").join("x.mp4")));
        assert!(!within(&folder, &folder.join("game").join("..").join("..").join("x.mp4")));
        assert!(!within(&folder, &folder.join("..").join("Tape").join("x.mp4")));
        assert!(!within(&folder, Path::new("x.mp4")));
        assert!(!within(&folder, &folder.join("clip.mp4:hidden.mp4")));
    }
}
