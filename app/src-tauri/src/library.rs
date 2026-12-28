//! Changing what's in the clips folder from the gallery: trimming, repairing, deleting, renaming and
//! starring.
//! Every path comes from the webview, so each is checked to be a video in the clips folder first.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use tape_core::mp4::repair;
use tape_core::mp4::trim::{self, Info};
use tape_core::naming;
use tauri::{AppHandle, Emitter, Manager};

use crate::commands::{clip_file, clip_key, thumbnails};
use crate::state::{JsonFile, Shared};

const THUMBNAIL_GRACE: Duration = Duration::from_secs(10 * 60);
/// A temporary file nothing has written to for this long was left by a crash.
const LEFTOVER_AGE: Duration = Duration::from_secs(60 * 60);

/// Starred clips, by path. Kept in a file of their own beside the settings.
pub struct Stars(Mutex<JsonFile<BTreeSet<String>>>);

impl Stars {
    pub fn load(app: &AppHandle) -> Stars {
        Stars(Mutex::new(JsonFile::load(app.state::<Shared>().settings_path.with_file_name("stars.json"))))
    }

    pub fn has(&self, path: &str) -> bool {
        self.0.lock().unwrap().value.contains(path)
    }

    fn change(&self, f: impl FnOnce(&mut BTreeSet<String>)) {
        let mut stars = self.0.lock().unwrap();
        f(&mut stars.value);
        stars.save();
    }
}

/// Whether two paths name the same file. Windows ignores case and takes either slash, and the same
/// folder can come in two spellings: the engine's has the game's name, the gallery's the one the
/// folder was made with. Matching a little more than Windows would is fine, since this is for
/// leaving files alone.
#[cfg(windows)]
pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    // Almost every gallery entry differs from the active recording at the filename.
    let mut b = b.components().rev();
    for part in a.components().rev() {
        let Some(other) = b.next() else { return false };
        let (x, y) = (part.as_os_str(), other.as_os_str());
        if x.eq_ignore_ascii_case(y) {
            continue;
        }
        if x.is_ascii() && y.is_ascii() || !x.to_string_lossy().chars().flat_map(char::to_uppercase)
            .eq(y.to_string_lossy().chars().flat_map(char::to_uppercase)) {
            return false;
        }
    }
    b.next().is_none()
}

#[cfg(not(windows))]
pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    a == b
}

/// A finished video in the clips folder, not the recording still being written.
fn check(app: &AppHandle, path: &str) -> Result<PathBuf, String> {
    let (writing, finishing) = {
        let shared = app.state::<Shared>();
        let status = shared.status.lock().unwrap();
        (status.recording_path.clone(), status.finishing.clone())
    };
    let file = clip_file(app, path).ok_or("That file isn't in the clips folder any more.")?;
    let busy = |p: &String| same_path(Path::new(p), &file);
    if writing.as_ref().is_some_and(busy) {
        return Err("That recording is still going.".into());
    }
    if finishing.iter().any(busy) {
        return Err("That recording is still being saved. Try again in a moment.".into());
    }
    Ok(file)
}

fn thumbnail_of(app: &AppHandle, path: &Path) -> Option<(PathBuf, f64)> {
    let key = clip_key(path)?;
    crate::commands::thumbnail(&app.state::<Shared>().thumbnails, &key)
}

#[tauri::command]
pub async fn clip_info(app: AppHandle, path: String) -> Result<Info, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = check(&app, &path)?;
        trim::info(&path).map_err(|e| format!("Can't trim this file: {e}."))
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn frame_times(app: AppHandle, path: String, at: f64) -> Result<Vec<f64>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = check(&app, &path)?;
        trim::frame_times(&path, at).map_err(|e| format!("Can't read frame times: {e}."))
    }).await.map_err(|e| e.to_string())?
}

/// Saves the part between `start` and `end` seconds as a new file beside the original, which is
/// left as it was. Returns the new file's path.
#[tauri::command]
pub async fn trim_clip(app: AppHandle, path: String, start: f64, end: f64) -> Result<String, String> {
    let path = check(&app, &path)?;
    let reserved = Reserved::new(&path);
    let to = reserved.0.clone();
    let made = to.clone();
    let result = tauri::async_runtime::spawn_blocking(move || trim::trim_new(&path, &made, start, end))
        .await
        .map_err(|e| e.to_string())?;
    match result {
        Ok(_) => {
            let _ = app.emit("library-changed", ());
            Ok(to.display().to_string())
        }
        Err(e) => Err(format!("Couldn't trim: {e}.")),
    }
}

/// Trim targets in use. Two trims of one clip at once (a double click, or the window and the
/// overlay) would otherwise pick the same new name and write the same temporary file.
static TRIMMING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// A trim target nobody else is writing, held until dropped.
struct Reserved(PathBuf);

impl Reserved {
    fn new(source: &Path) -> Reserved {
        let mut busy = TRIMMING.lock().unwrap();
        let to = naming::trimmed_path_where(source, |p| !p.exists() && !busy.iter().any(|b| same_path(b, p)));
        busy.push(to.clone());
        Reserved(to)
    }
}

impl Drop for Reserved {
    fn drop(&mut self) {
        TRIMMING.lock().unwrap().retain(|p| *p != self.0);
    }
}

/// Finishes a recording a crash left unfinished, in place (see `mp4::repair`), so it can be trimmed
/// and plays everywhere. Returns its length in seconds.
#[tauri::command]
pub async fn repair_clip(app: AppHandle, path: String) -> Result<f64, String> {
    let file = check(&app, &path)?;
    let old_key = clip_key(&file);
    let thumb = thumbnail_of(&app, &file);
    let target = file.clone();
    let result = tauri::async_runtime::spawn_blocking(move || repair::repair(&target)).await.map_err(|e| e.to_string())?;
    let repaired = result.map_err(|e| format!("Couldn't repair it: {e}."))?;
    // The key goes by size and time, which both changed: the thumbnail and any link follow it.
    let new_key = clip_key(&file);
    if let (Some((old, seconds)), Some(key)) = (thumb, &new_key) {
        let shared = app.state::<Shared>();
        let _ = std::fs::rename(old, shared.thumbnails.join(format!("{key}_{}.jpg", (seconds * 1000.0) as u64)));
    }
    if let (Some(old), Some(new)) = (old_key, new_key) {
        crate::share::moved(&app, &old, &new);
    }
    let _ = app.emit("library-changed", ());
    Ok(repaired.seconds)
}

/// To the Recycle Bin, so a slip can be undone from there.
#[tauri::command]
pub fn delete_clip(app: AppHandle, path: String) -> Result<(), String> {
    let file = check(&app, &path)?;
    let thumb = thumbnail_of(&app, &file);
    recycle(&file).map_err(|e| format!("Couldn't delete it: {e}"))?;
    if let Some((thumb, _)) = thumb {
        let _ = std::fs::remove_file(thumb);
    }
    app.state::<Stars>().change(|s| {
        s.remove(&path);
    });
    let _ = app.emit("library-changed", ());
    Ok(())
}

/// Renames in place, keeping the ending that says whether it's a clip or a recording. Returns the
/// new path.
#[tauri::command]
pub fn rename_clip(app: AppHandle, path: String, name: String) -> Result<String, String> {
    let file = check(&app, &path)?;
    let to = naming::renamed_path(&file, &name).ok_or("That name has nothing a file name can use.")?;
    if to == file {
        return Ok(path);
    }
    // Windows names ignore case: "clip" to "Clip" is the same file, not a clash.
    let same_file = to.to_string_lossy().eq_ignore_ascii_case(&file.to_string_lossy());
    if to.exists() && !same_file {
        return Err("There's already a clip with that name.".into());
    }
    let old_key = clip_key(&file);
    let thumb = thumbnail_of(&app, &file);
    std::fs::rename(&file, &to).map_err(|e| format!("Couldn't rename it: {e}"))?;
    // The key comes from the path, so the thumbnail moves with the file instead of being made
    // again, and a shared link is told where its clip went.
    let new_key = clip_key(&to);
    if let (Some((old, seconds)), Some(key)) = (thumb, &new_key) {
        let shared = app.state::<Shared>();
        let _ = std::fs::rename(old, shared.thumbnails.join(format!("{key}_{}.jpg", (seconds * 1000.0) as u64)));
    }
    if let (Some(old), Some(new)) = (old_key, new_key) {
        crate::share::moved(&app, &old, &new);
    }
    let new = to.display().to_string();
    let stars = app.state::<Stars>();
    if stars.has(&path) {
        stars.change(|s| {
            s.remove(&path);
            s.insert(new.clone());
        });
    }
    let _ = app.emit("library-changed", ());
    Ok(new)
}

/// The temporary names clips are written and trimmed under (`x.DVR.part`, `x.trim.tmp`). Not every
/// `.part`: in a clips folder that's also used for something else that can be a browser's download.
fn is_unfinished_write(name: &str) -> bool {
    let name = name.to_lowercase();
    name.ends_with(".dvr.part") || name.ends_with(".trim.tmp")
}

/// What a share writes in its cache folder: the smaller copy, and the step that moves its index.
fn is_share_copy(name: &str) -> bool {
    let name = name.to_lowercase();
    name.ends_with(".mp4") || name.ends_with(".faststart.tmp")
}

fn clear_old_copies(dir: &Path, age: Duration) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if !crate::share::is_copy_workspace(&entry.file_name().to_string_lossy()) {
            // Older builds wrote the copy directly in the cache folder.
            remove_leftover(&entry, is_share_copy, age);
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() && meta.modified().is_ok_and(|t| t.elapsed().is_ok_and(|e| e >= age)) {
            // After a crash, remove only known files. Never follow a link or recurse.
            remove_leftovers(&entry.path(), is_share_copy, age);
            let _ = std::fs::remove_dir(entry.path());
        }
    }
}

/// Deletes the files directly in `dir` whose name is `ours` and which nothing has written to for `age`.
fn remove_leftovers(dir: &Path, ours: fn(&str) -> bool, age: Duration) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        remove_leftover(&entry, ours, age);
    }
}

fn remove_leftover(entry: &std::fs::DirEntry, ours: fn(&str) -> bool, age: Duration) {
    if !ours(&entry.file_name().to_string_lossy()) {
        return;
    }
    let Ok(meta) = entry.metadata() else { return };
    let old = meta.modified().is_ok_and(|t| t.elapsed().is_ok_and(|e| e >= age));
    if meta.is_file() && old {
        let _ = std::fs::remove_file(entry.path());
    }
}

/// Files a crash left half-written, thumbnails nobody's file has any more (deleted outside tape, or keyed the way older versions
/// did) and stars on files that are gone. Cheap, so it runs at every start. Skipped while the clips
/// folder can't be reached (a drive that isn't plugged in), where everything would look gone.
pub fn prune(app: &AppHandle) {
    if let Ok(copies) = crate::share::copies_folder(app) {
        clear_old_copies(&copies, LEFTOVER_AGE);
    }
    let shared = app.state::<Shared>();
    let folder = shared.folder();
    let (library, complete) = crate::catalog::scan_with(&folder, |entry| remove_leftover(entry, is_unfinished_write, LEFTOVER_AGE));
    if !complete {
        // A permission error or missing drive is no evidence that old clips are gone.
        return;
    }
    let keys: HashSet<String> = library.keys().collect();
    // Not one the gallery may be writing for a clip saved since the list above was made.
    let fresh = |path: &Path| {
        std::fs::metadata(path).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().map_or(true, |age| age < THUMBNAIL_GRACE))
    };
    for (key, (path, _)) in thumbnails(&shared.thumbnails) {
        if !keys.contains(&key) && !fresh(&path) {
            let _ = std::fs::remove_file(path);
        }
    }
    let stars = app.state::<Stars>();
    let gone = |star: &String| {
        let path = Path::new(star);
        matches!(path.try_exists(), Ok(false)) && (path.starts_with(&folder) || path.parent().is_some_and(Path::is_dir))
    };
    // Checking a drive can take seconds. Don't keep the gallery waiting for the stars lock.
    let paths = stars.0.lock().unwrap().value.clone();
    let missing: HashSet<_> = paths.into_iter().filter(gone).collect();
    if !missing.is_empty() {
        stars.change(|s| s.retain(|star| !missing.contains(star)));
    }
}

#[tauri::command]
pub fn star_clip(app: AppHandle, path: String, on: bool) -> Result<(), String> {
    check(&app, &path)?;
    app.state::<Stars>().change(|s| {
        if on {
            s.insert(path.clone());
        } else {
            s.remove(&path);
        }
    });
    let _ = app.emit("clip-star", (&path, on));
    Ok(())
}

#[cfg(windows)]
fn recycle(path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::{
        SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FO_DELETE, SHFILEOPSTRUCTW,
    };
    // A list of paths, each ending in a null, with one more null after the last.
    let from: Vec<u16> = path.as_os_str().encode_wide().chain([0, 0]).collect();
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO.0 | FOF_NOCONFIRMATION.0 | FOF_NOERRORUI.0 | FOF_SILENT.0) as u16,
        ..Default::default()
    };
    let code = unsafe { SHFileOperationW(&mut op) };
    if code != 0 || op.fAnyOperationsAborted.as_bool() {
        return Err(format!("Windows error {code:#x}. The file may be open in another program."));
    }
    if path.exists() {
        return Err("Windows didn't remove it.".into());
    }
    Ok(())
}

/// Only the test runs on Linux get here; there's no recycle bin worth finding.
#[cfg(not(windows))]
fn recycle(path: &Path) -> Result<(), String> {
    std::fs::remove_file(path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    #[test]
    fn the_same_file_in_another_spelling() {
        let path = Path::new("Tape/Counter-Strike 2/a.mp4");
        assert!(same_path(path, Path::new("Tape/Counter-Strike 2/a.mp4")));
        assert!(!same_path(path, Path::new("Tape/Counter-Strike 2/b.mp4")));
        assert!(!same_path(path, Path::new("Tape/Counter-Strike 2")));
        assert_eq!(same_path(path, Path::new("Tape/Counter-strike 2/A.MP4")), cfg!(windows));
    }

    #[cfg(windows)]
    #[test]
    fn slashes_and_letters_outside_ascii_do_not_make_another_file() {
        assert!(same_path(Path::new(r"C:\Vidéos\Tape\ΑΣ\a.mp4"), Path::new("c:/VIDÉOS/tape/ας/a.mp4")));
        assert!(!same_path(Path::new(r"C:\Tape\a.mp4"), Path::new(r"D:\Tape\a.mp4")));
    }

    #[test]
    fn crashed_share_cleanup_only_visits_its_own_workspaces() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let work = dir.join(".tape-share-012345abcdef");
        let other = dir.join("something-else");
        for path in [&work, &other] {
            std::fs::create_dir(path).unwrap();
            std::fs::write(path.join("copy.mp4"), b"partial").unwrap();
        }
        std::fs::write(dir.join("legacy.mp4"), b"old").unwrap();
        clear_old_copies(dir, LEFTOVER_AGE);
        assert!(work.join("copy.mp4").exists());
        clear_old_copies(dir, Duration::ZERO);
        assert!(!work.exists());
        assert!(!dir.join("legacy.mp4").exists());
        assert!(other.join("copy.mp4").exists());
    }

    #[test]
    fn only_old_files_of_tapes_own_are_cleared_away() {
        let dir = std::env::temp_dir().join(format!("tape-leftovers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("folder.trim.tmp")).unwrap();
        let file = |name: &str, age: Duration| {
            let file = std::fs::File::create(dir.join(name)).unwrap();
            file.set_modified(SystemTime::now() - age).unwrap();
        };
        let old = LEFTOVER_AGE * 2;
        file("CS2 2026.11.01 - 20.00.00.00.DVR.part", old);
        file("CS2 trim.DVR.trim.tmp", old);
        file("new.DVR.part", Duration::ZERO);
        file("download.mkv.part", old);
        file("CS2.DVR.mp4", old);
        remove_leftovers(&dir, is_unfinished_write, LEFTOVER_AGE);
        let mut left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, ["CS2.DVR.mp4", "download.mkv.part", "folder.trim.tmp", "new.DVR.part"]);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
