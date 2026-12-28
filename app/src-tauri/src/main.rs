#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod catalog;
mod commands;
mod cue;
mod hotkeys;
mod library;
mod overlay;
mod perf;
mod share;
mod state;
mod supervisor;
mod tray;
mod update;

use std::path::Path;

use tauri::{AppHandle, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};

const HIDDEN_ARG: &str = "--minimized";

/// Show the window, creating it if it was closed. Closing destroys the webview, so only the tray
/// and the engine stay resident during a game.
pub fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    state::send(app, &tape_core::ipc::Command::Probe);
    let _ = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
        .title("tape")
        .inner_size(1040.0, 720.0)
        .min_inner_size(900.0, 560.0)
        // Frameless: the UI draws its own title bar.
        .decorations(false)
        .shadow(true)
        .theme(Some(tauri::Theme::Dark))
        .background_color(tauri::window::Color(20, 21, 23, 255))
        .build();
}

struct CopyArgs<'a> {
    input: &'a Path,
    output: &'a Path,
    log: Option<&'a Path>,
    range: Option<(f64, f64)>,
}

/// A malformed selection must never silently turn into a whole-file copy.
fn copy_args(args: &[String]) -> Option<CopyArgs<'_>> {
    let [input, output, rest @ ..] = args else { return None };
    if input.starts_with("--") || output.starts_with("--") {
        return None;
    }
    let (input, output) = (Path::new(input), Path::new(output));
    let (log, options) = match rest {
        [path, more @ ..] if !path.starts_with("--") => {
            let path = Path::new(path);
            if commands::is_mp4(path) || library::same_path(path, input) || library::same_path(path, output) {
                return None;
            }
            (Some(path), more)
        }
        _ => (None, rest),
    };
    let range = match options {
        [] => None,
        [flag, a, b] if flag == "--range" => {
            let (from, to) = (a.parse::<f64>().ok()?, b.parse::<f64>().ok()?);
            if !from.is_finite() || !to.is_finite() || from < 0.0 || to <= from {
                return None;
            }
            Some((from, to))
        }
        _ => return None,
    };
    Some(CopyArgs { input, output, log, range })
}

#[test]
fn share_copy_only_accepts_complete_ranges_and_a_separate_log() {
    let options = |tail: &[&str]| {
        let args: Vec<String> = ["clip.mp4", "out.mp4"].into_iter().chain(tail.iter().copied()).map(String::from).collect();
        copy_args(&args).map(|a| (a.log.map(Path::to_path_buf), a.range))
    };
    assert_eq!(options(&[]), Some((None, None)));
    assert_eq!(options(&["copy.log"]), Some((Some("copy.log".into()), None)));
    assert_eq!(options(&["--range", "0", "3.25"]), Some((None, Some((0.0, 3.25)))));
    assert_eq!(options(&["copy.log", "--range", "1", "2"]), Some((Some("copy.log".into()), Some((1.0, 2.0)))));
    for bad in [
        "--range", "--range 1", "--range 1 nope", "--range NaN 3", "--range 0 inf", "--range -1 2",
        "--range 1 1", "--range 2 1", "--range 0 1 extra", "--range=1", "copy.log --range 2", "clip.mp4",
    ] {
        assert!(options(&bad.split_whitespace().collect::<Vec<_>>()).is_none(), "{bad}");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        // The same executable runs the engine, with no UI loaded, under the supervisor.
        Some("--engine") => {
            if let Some(path) = args.get(2) {
                tape_engine::log::init(Path::new(path));
            }
            std::process::exit(tape_engine::main());
        }
        Some("--self-test") => {
            let path = args.get(2).map_or("tape-self-test.txt", String::as_str);
            let settings = args.get(3).map(Path::new);
            std::process::exit(tape_engine::self_test(Path::new(path), settings));
        }
        Some("--gpu-load") => {
            let number = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).and_then(|v| v.parse::<u32>().ok());
            let seconds = args.get(2).and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite()).unwrap_or(8.0);
            std::process::exit(tape_engine::gpu_load(seconds, number("--loops"), number("--pid")));
        }
        Some("--share-copy") => {
            let Some(copy) = copy_args(&args[2..]) else { std::process::exit(2) };
            if let Some(path) = copy.log {
                tape_engine::log::init(path);
            }
            std::process::exit(tape_engine::share_copy(copy.input, copy.output, copy.range));
        }
        _ => {}
    }
    let start_hidden = args.iter().any(|a| a == HIDDEN_ARG);
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_window(app)))
        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, Some(vec![HIDDEN_ARG])))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(hotkeys::plugin())
        .setup(move |app| {
            let handle = app.handle();
            let (shared, first_run) = state::Shared::load(handle);
            app.manage(shared);
            app.manage(share::Shares::load(handle));
            app.manage(library::Stars::load(handle));
            app.manage(catalog::Recordings::default());
            commands::allow_media(handle);
            if first_run {
                // Replay is only useful if it's already running when something happens.
                let _ = app.autolaunch().enable();
            }
            update::init(handle);
            tray::create(handle)?;
            hotkeys::register(handle);
            hotkeys::start_retrying(handle);
            supervisor::start(handle.clone());
            if !start_hidden {
                show_window(handle);
            }
            let prune = handle.clone();
            std::thread::spawn(move || library::prune(&prune));
            Ok(())
        })
        .on_window_event(|window, event| {
            // A key capture left running when the window went away would keep every hotkey off.
            if window.label() == "main" && matches!(event, WindowEvent::Focused(false) | WindowEvent::Destroyed) {
                // Queued for after this callback rather than run inside it.
                let app = window.app_handle().clone();
                std::thread::spawn(move || hotkeys::resume_if_paused(&app));
            }
            // However the panel went (its webview crashed, say), the game gets Esc back. Unless it
            // has been opened again by the time this runs.
            if window.label() == "overlay" && matches!(event, WindowEvent::Destroyed) {
                let app = window.app_handle().clone();
                std::thread::spawn(move || {
                    if !overlay::is_open(&app) {
                        hotkeys::grab_escape(&app, false);
                    }
                });
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::view,
            commands::save_settings,
            commands::save_clip,
            commands::save_short_clip,
            commands::toggle_recording,
            commands::toggle_replay,
            commands::open_folder,
            commands::open_file,
            commands::reveal_file,
            commands::open_log,
            commands::pick_folder,
            commands::self_test,
            perf::perf_test,
            update::update_state,
            update::check_update,
            update::install_update,
            catalog::recent,
            catalog::clips,
            catalog::check_recordings,
            commands::save_thumb,
            commands::hide_overlay,
            commands::overlay_player,
            commands::open_main,
            commands::ui_test_overlay,
            commands::ui_test_done,
            commands::set_autostart,
            commands::pause_hotkeys,
            commands::resume_hotkeys,
            share::share_clip,
            share::save_and_share_clip,
            share::cancel_share,
            share::share_jobs,
            share::share_usage,
            share::unshare,
            share::copy_text,
            library::clip_info,
            library::frame_times,
            library::trim_clip,
            library::repair_clip,
            library::delete_clip,
            library::rename_clip,
            library::star_clip,
        ])
        .build(tauri::generate_context!())
        .expect("failed to start")
        .run(|_app, event| {
            // Closing the window isn't quitting: replay keeps running from the tray.
            if let RunEvent::ExitRequested { api, code, .. } = event {
                if code.is_none() {
                    api.prevent_exit();
                }
            }
        });
}
