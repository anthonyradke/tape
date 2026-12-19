use std::sync::atomic::Ordering;
use std::sync::Mutex;

use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, Wry};

use crate::commands;
use crate::state::{Light, Shared};
use crate::{supervisor, update};

const TRAY_ID: &str = "tape";

/// Light, recording wanted, replay on, problem, update on offer and whether it can be installed now.
type Shown = (Light, bool, bool, Option<String>, Option<(String, bool)>);

/// What the tray currently shows, to avoid touching it when nothing changed. Only used on the main
/// thread, along with the tray itself, so the two can't get out of step.
static SHOWN: Mutex<Option<Shown>> = Mutex::new(None);

fn icon(light: Light) -> tauri::Result<Image<'static>> {
    let bytes: &[u8] = match light {
        Light::Idle => include_bytes!("../icons/tray-idle.png"),
        Light::Replay => include_bytes!("../icons/tray-replay.png"),
        Light::Recording => include_bytes!("../icons/tray-recording.png"),
        Light::Trouble => include_bytes!("../icons/tray-trouble.png"),
    };
    Image::from_bytes(bytes)
}

fn build_menu(app: &AppHandle) -> tauri::Result<Menu<Wry>> {
    let shared = app.state::<Shared>();
    let settings = shared.settings.lock().unwrap().clone();
    // Not the status: after an engine crash mid-recording that says stopped while the supervisor
    // brings it back, and "Start recording" there would cancel the resume.
    let wanted = shared.recording_wanted.load(Ordering::Relaxed);
    let menu = Menu::new(app)?;
    let label = |text: &str, key: &str| if key.is_empty() { text.to_string() } else { format!("{text}\t{key}") };
    let keys = &settings.hotkeys;
    menu.append(&MenuItem::with_id(app, "clip", label("Save clip", &keys.save_clip), settings.replay, None::<&str>)?)?;
    let record = if wanted { "Stop recording" } else { "Start recording" };
    menu.append(&MenuItem::with_id(app, "record", label(record, &keys.toggle_recording), true, None::<&str>)?)?;
    menu.append(&CheckMenuItem::with_id(app, "replay", label("Instant replay", &keys.toggle_replay), true, settings.replay, None::<&str>)?)?;
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    if let Some((version, free)) = update_on_offer(app) {
        menu.append(&MenuItem::with_id(app, "update", format!("Update to tape {version}"), free, None::<&str>)?)?;
    }
    menu.append(&MenuItem::with_id(app, "folder", "Open clips folder", true, None::<&str>)?)?;
    menu.append(&MenuItem::with_id(app, "open", "Open tape", true, None::<&str>)?)?;
    menu.append(&MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?)?;
    Ok(menu)
}

/// The version on offer, and whether it can be installed now. Updating restarts the engine, so it
/// waits for a recording to end and for saves to finish.
fn update_on_offer(app: &AppHandle) -> Option<(String, bool)> {
    let version = update::status(app).available?;
    Some((version, update::blocked(app).is_none()))
}

pub fn create(app: &AppHandle) -> tauri::Result<()> {
    TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon(Light::Idle)?)
        .tooltip("tape")
        .menu(&build_menu(app)?)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "clip" => commands::do_save_clip(app),
            "record" => commands::do_toggle_recording(app),
            "replay" => commands::do_toggle_replay(app),
            "update" => {
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(e) = update::install(&app).await {
                        let _ = app.emit("error", format!("Update failed: {e}"));
                    }
                });
            }
            "folder" => commands::reveal_folder(app),
            "open" => crate::show_window(app),
            "quit" => {
                supervisor::shutdown(app);
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                crate::show_window(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

/// Brings the icon, tooltip and menu up to date. Cheap when nothing changed. The work is sent to
/// the main thread and not waited for: that thread can be busy for seconds, which the supervisor
/// mustn't be. Each refresh reads the state when it runs, so the last one always shows the latest.
pub fn refresh(app: &AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || refresh_now(&handle));
}

fn refresh_now(app: &AppHandle) {
    // Before anything is remembered as shown: this runs once before the tray exists.
    let Some(tray) = app.tray_by_id(TRAY_ID) else { return };
    let shared = app.state::<Shared>();
    let mut health = shared.health.lock().unwrap().clone();
    let wanted = shared.recording_wanted.load(Ordering::Relaxed);
    let (replay, save_key) = {
        let settings = shared.settings.lock().unwrap();
        (settings.replay, settings.hotkeys.save_clip.clone())
    };
    // Replay running with no key to save it is the quiet failure this whole app is against.
    if !save_key.is_empty() && shared.hotkey_errors.lock().unwrap().contains(&save_key) && health.problem.is_none() {
        health.light = Light::Trouble;
        health.problem = Some(format!("{save_key} is taken by another app, so it can't save clips"));
    }
    let now = (health.light, wanted, replay, health.problem.clone(), update_on_offer(app));
    {
        let mut shown = SHOWN.lock().unwrap();
        if shown.as_ref() == Some(&now) {
            return;
        }
        *shown = Some(now);
    }
    let _ = tray.set_icon(icon(health.light).ok());
    let tooltip = match (&health.problem, health.light) {
        (Some(problem), _) => format!("tape: {problem}"),
        (None, Light::Recording) => "tape: recording".to_string(),
        (None, Light::Replay) => "tape: instant replay on".to_string(),
        _ => "tape: off".to_string(),
    };
    let _ = tray.set_tooltip(Some(tooltip));
    if let Ok(menu) = build_menu(app) {
        let _ = tray.set_menu(Some(menu));
    }
}
