use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ChildStdin;
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::sync::Mutex;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Serialize;
use tape_core::ipc::{Command, Probe, Status};
use tape_core::settings::Settings;
use tauri::{AppHandle, Manager};

/// How often a file that's there but can't be read is tried, and the wait in between.
const READ_TRIES: u32 = 5;
const READ_WAIT: Duration = Duration::from_millis(200);

/// What the tray and the UI show at a glance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Light {
    /// Starting up, or everything switched off by choice.
    #[default]
    Idle,
    Replay,
    Recording,
    Trouble,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Health {
    pub light: Light,
    /// Why it's in trouble, in plain words.
    pub problem: Option<String>,
    pub engine_restarts: u32,
    pub last_restart: Option<String>,
}

pub struct Shared {
    pub settings: Mutex<Settings>,
    pub status: Mutex<Status>,
    pub probe: Mutex<Probe>,
    pub health: Mutex<Health>,
    pub hotkey_errors: Mutex<Vec<String>>,
    pub engine_stdin: Mutex<Option<ChildStdin>>,
    /// Recording the user asked for, carried across an engine restart.
    pub recording_wanted: AtomicBool,
    pub quitting: AtomicBool,
    /// The supervisor has finished and no engine is running.
    pub engine_stopped: AtomicBool,
    /// The running engine's process id, 0 for none, for the performance test's GPU counters.
    pub engine_pid: AtomicU32,
    pub self_test: Mutex<Option<String>>,
    pub log_path: PathBuf,
    pub settings_path: PathBuf,
    /// Held from reading the settings to having them on disk, so of two saves at once the newer
    /// one lands last.
    saving: Mutex<()>,
    /// Gallery thumbnails, a cache that's safe to delete.
    pub thumbnails: PathBuf,
}

impl Shared {
    /// Reads the settings file; a missing one means defaults, a damaged one keeps what still
    /// reads and is copied to settings.json.bad before being written over. True if this is the
    /// first run.
    pub fn load(app: &AppHandle) -> (Shared, bool) {
        let dir = app.path().app_config_dir().unwrap_or_else(|_| PathBuf::from("."));
        let _ = fs::create_dir_all(&dir);
        let settings_path = dir.join("settings.json");
        // Antivirus or a sync tool can hold the file for a moment at sign-in.
        let read = read_retrying(|| fs::read(&settings_path), READ_TRIES, READ_WAIT);
        let first_run = matches!(&read, Err(e) if e.kind() == std::io::ErrorKind::NotFound);
        let (settings, damaged) = match read.map(String::from_utf8) {
            Ok(Ok(text)) => Settings::from_json_lenient(&text),
            Ok(Err(_)) => (Settings::default(), true),
            Err(_) => (Settings::default(), !first_run),
        };
        // Only write over a file that couldn't be read once a copy of it is safe. Otherwise it's
        // left alone until the user changes a setting.
        let keep_file = damaged && fs::copy(&settings_path, settings_path.with_extension("json.bad")).is_err();
        #[cfg(windows)]
        if let Some(videos) = known_videos_folder() {
            tape_core::naming::set_videos_folder(videos);
        }
        let mut settings = settings;
        if settings.folder.is_empty() {
            match tape_core::naming::earlier_folder() {
                Some(earlier) => settings.folder = earlier.display().to_string(),
                None => tape_core::naming::rename_old_default_folder(),
            }
        }
        let thumbnails = app.path().app_cache_dir().unwrap_or_else(|_| dir.clone()).join("thumbnails");
        let log_path = app.path().app_log_dir().unwrap_or(dir).join("engine.log");
        let shared = Shared {
            settings: Mutex::new(settings.normalized()),
            status: Mutex::default(),
            probe: Mutex::default(),
            health: Mutex::default(),
            hotkey_errors: Mutex::default(),
            engine_stdin: Mutex::new(None),
            recording_wanted: AtomicBool::new(false),
            quitting: AtomicBool::new(false),
            engine_stopped: AtomicBool::new(false),
            engine_pid: AtomicU32::new(0),
            self_test: Mutex::new(None),
            log_path,
            settings_path,
            saving: Mutex::new(()),
            thumbnails,
        };
        if !keep_file {
            shared.persist();
        }
        (shared, first_run)
    }

    pub fn persist(&self) {
        let _saving = self.saving.lock().unwrap();
        let Ok(text) = serde_json::to_string_pretty(&*self.settings.lock().unwrap()) else { return };
        let _ = replace_file(&self.settings_path, &text);
    }

    pub fn folder(&self) -> PathBuf {
        let folder = self.settings.lock().unwrap().folder.clone();
        if folder.is_empty() {
            tape_core::naming::default_folder()
        } else {
            PathBuf::from(folder)
        }
    }
}

/// The Videos folder from Windows, wherever the user has moved it.
#[cfg(windows)]
fn known_videos_folder() -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{SHGetKnownFolderPath, FOLDERID_Videos, KF_FLAG_DEFAULT};
    unsafe {
        let raw = SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DEFAULT, None).ok()?;
        let path = raw.to_string().ok();
        CoTaskMemFree(Some(raw.0 as *const _));
        path.filter(|p| !p.is_empty()).map(PathBuf::from)
    }
}

/// The settings as the engine gets them: without the share server and its key, which it has no
/// use for and which then can't end up anywhere it writes. An empty folder is filled in, since
/// only this process knows where Windows keeps Videos.
pub fn for_engine(settings: &Settings) -> Command {
    let mut settings = settings.clone();
    if settings.folder.is_empty() {
        settings.folder = tape_core::naming::default_folder().display().to_string();
    }
    settings.share_server.clear();
    settings.share_key.clear();
    Command::Configure { settings: Box::new(settings) }
}

/// Sends a command to the engine, and says whether it got there. While it's restarting there is
/// nobody to tell, and the supervisor brings a new engine up to date with the current settings
/// anyway, but a save has to say it didn't happen (`supervisor::save_clip`).
pub fn send(app: &AppHandle, command: &Command) -> bool {
    let Some(shared) = app.try_state::<Shared>() else { return false };
    let mut stdin = shared.engine_stdin.lock().unwrap();
    write_command(&mut stdin, command)
}

/// `send`, for a caller already holding the engine's stdin.
pub fn write_command(stdin: &mut Option<ChildStdin>, command: &Command) -> bool {
    let Some(pipe) = stdin.as_mut() else { return false };
    let Ok(mut line) = serde_json::to_vec(command) else { return false };
    line.push(b'\n');
    if pipe.write_all(&line).and_then(|_| pipe.flush()).is_err() {
        *stdin = None;
        return false;
    }
    true
}

/// `read`, tried again after `wait` while it fails with anything but "not found".
fn read_retrying(mut read: impl FnMut() -> std::io::Result<Vec<u8>>, tries: u32, wait: Duration) -> std::io::Result<Vec<u8>> {
    let mut result = read();
    for _ in 1..tries {
        match &result {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => std::thread::sleep(wait),
            _ => break,
        }
        result = read();
    }
    result
}

/// Replaces `path` by way of a temporary file beside it that's on disk before it takes the name, so
/// a crash or power cut mid-write leaves the old file. One writer at a time: the temporary name is
/// always the same.
fn replace_file(path: &Path, text: &str) -> std::io::Result<()> {
    let temporary = path.with_extension("tmp");
    let mut file = fs::File::create(&temporary)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)
}

/// What's in a JSON file, empty if there isn't one. One that can't be read is copied to
/// <name>.json.bad first. None when even that fails: the file then mustn't be written over, since
/// another program may only be holding it for a moment.
fn read_json<T: Default + DeserializeOwned>(path: &Path, tries: u32) -> Option<T> {
    let parse = |bytes: Vec<u8>| serde_json::from_slice::<T>(&bytes).ok();
    match read_retrying(|| fs::read(path), tries, READ_WAIT) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(T::default()),
        Err(_) => {}
        Ok(bytes) => {
            if let Some(value) = parse(bytes) {
                return Some(value);
            }
        }
    }
    let bad = path.with_extension("json.bad");
    fs::copy(path, &bad).ok()?;
    // If it was only locked and has been let go of since, the copy is a good one.
    Some(fs::read(&bad).ok().and_then(parse).unwrap_or_default())
}

/// A collection kept in a JSON file beside the settings (stars, moved links), written on `save`.
#[derive(Default)]
pub struct JsonFile<T> {
    path: PathBuf,
    pub value: T,
    /// `value` has what the file had, so the file may be written over.
    loaded: bool,
}

impl<T> JsonFile<T>
where
    T: Default + Serialize + DeserializeOwned + IntoIterator + Extend<<T as IntoIterator>::Item>,
{
    pub fn load(path: PathBuf) -> JsonFile<T> {
        let read = read_json(&path, READ_TRIES);
        JsonFile { path, loaded: read.is_some(), value: read.unwrap_or_default() }
    }

    /// A file that couldn't be read or copied at startup is tried again here, and what it has joins
    /// what changed since. Until that works it's left alone.
    pub fn save(&mut self) {
        if !self.loaded {
            let Some(saved) = read_json::<T>(&self.path, 1) else { return };
            let newer = std::mem::replace(&mut self.value, saved);
            self.value.extend(newer);
            self.loaded = true;
        }
        let Ok(text) = serde_json::to_string_pretty(&self.value) else { return };
        let _ = replace_file(&self.path, &text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeSet, HashMap};
    use std::io::{Error, ErrorKind};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tape-state-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_json_file_comes_back_as_it_was_saved() {
        let dir = scratch("roundtrip");
        let path = dir.join("stars.json");
        let mut stars: JsonFile<BTreeSet<String>> = JsonFile::load(path.clone());
        assert!(stars.value.is_empty());
        stars.value.insert("a.mp4".into());
        stars.save();
        assert!(JsonFile::<BTreeSet<String>>::load(path.clone()).value.contains("a.mp4"));
        assert!(!path.with_extension("json.bad").exists());
        assert!(!path.with_extension("tmp").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_damaged_json_file_is_kept_aside_before_it_is_written_over() {
        let dir = scratch("damaged");
        let path = dir.join("stars.json");
        fs::write(&path, b"[\"a.mp4\", ").unwrap();
        let mut stars: JsonFile<BTreeSet<String>> = JsonFile::load(path.clone());
        assert!(stars.value.is_empty());
        assert_eq!(fs::read(path.with_extension("json.bad")).unwrap(), b"[\"a.mp4\", ");
        stars.value.insert("b.mp4".into());
        stars.save();
        assert_eq!(JsonFile::<BTreeSet<String>>::load(path).value.into_iter().collect::<Vec<_>>(), ["b.mp4"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_json_file_that_can_not_be_copied_is_left_alone_until_it_reads() {
        let dir = scratch("locked");
        let path = dir.join("links.json");
        // A folder in the way of the copy stands in for a file another program has locked.
        let bad = path.with_extension("json.bad");
        fs::create_dir(&bad).unwrap();
        fs::write(&path, b"not json").unwrap();
        let mut links: JsonFile<HashMap<String, String>> = JsonFile::load(path.clone());
        links.value.insert("a".into(), "new".into());
        links.save();
        assert_eq!(fs::read(&path).unwrap(), b"not json");
        // It reads again: what it had is kept, and the newer change wins.
        fs::write(&path, br#"{"a":"old","b":"c"}"#).unwrap();
        links.save();
        let saved = JsonFile::<HashMap<String, String>>::load(path).value;
        assert_eq!((saved["a"].as_str(), saved["b"].as_str()), ("new", "c"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_locked_file_is_read_again() {
        let mut calls = 0;
        let read = read_retrying(
            || {
                calls += 1;
                if calls < 3 { Err(Error::from(ErrorKind::PermissionDenied)) } else { Ok(b"{}".to_vec()) }
            },
            5,
            Duration::ZERO,
        );
        assert_eq!(read.unwrap(), b"{}");
        assert_eq!(calls, 3);
    }

    #[test]
    fn a_missing_file_is_not_waited_for() {
        let mut calls = 0;
        let read = read_retrying(
            || {
                calls += 1;
                Err(Error::from(ErrorKind::NotFound))
            },
            5,
            Duration::ZERO,
        );
        assert_eq!(read.unwrap_err().kind(), ErrorKind::NotFound);
        assert_eq!(calls, 1);
    }

    #[test]
    fn gives_up_after_the_last_try() {
        let mut calls = 0;
        let read = read_retrying(
            || {
                calls += 1;
                Err(Error::from(ErrorKind::PermissionDenied))
            },
            5,
            Duration::ZERO,
        );
        assert!(read.is_err());
        assert_eq!(calls, 5);
    }
}
