//! The capture page needs only the newest filenames and sizes. Keep that directory walk
//! independent of the gallery's thumbnails and MP4 headers, and both off the window thread.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use serde::Serialize;
use tape_core::ipc::Status;
use tauri::{AppHandle, Manager};

use crate::commands::{is_mp4, thumbnail_key, thumbnails};
use crate::library::{same_path, Stars};
use crate::state::Shared;

const RECENT: usize = 40;

#[derive(Serialize)]
pub struct Recent {
    games: Vec<String>,
    clips: Vec<Video>,
}

#[derive(Serialize)]
pub struct Video {
    path: PathBuf,
    game: String,
    kind: &'static str,
    bytes: u64,
    modified: u64,
}

impl Video {
    pub fn key(&self) -> String {
        thumbnail_key(&self.path, self.bytes, self.modified)
    }

    fn busy(&self, status: &Status) -> bool {
        status.recording_path.iter().chain(&status.finishing).any(|b| same_path(Path::new(b), &self.path))
    }
}

#[derive(Serialize)]
pub struct ClipFile {
    #[serde(flatten)]
    video: Video,
    name: String,
    key: String,
    thumb: Option<PathBuf>,
    seconds: Option<f64>,
    starred: bool,
    unfinished: bool,
}

/// Only the most recent gallery scan is retained. The key includes the path, file size and
/// modification time, so replacing or repairing a recording causes a new check.
#[derive(Default)]
pub struct Recordings(Mutex<HashMap<String, bool>>);

/// Visit the root and one level of game folders. On Windows the directory entries already
/// contain the file type, length and modification time. Avoid another lookup for each path.
pub fn scan(folder: &Path) -> Recent {
    let mut library = Recent { games: Vec::new(), clips: Vec::new() };
    library.read(folder, None);
    library
}

impl Recent {
    fn read(&mut self, folder: &Path, game: Option<&str>) {
        let Ok(entries) = std::fs::read_dir(folder) else { return };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() && game.is_none() {
                let name = entry.file_name().to_string_lossy().into_owned();
                self.read(&entry.path(), Some(&name));
                if name != tape_core::game::DESKTOP {
                    self.games.push(name);
                }
                continue;
            }
            if !kind.is_file() || !is_mp4(Path::new(&entry.file_name())) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            let Some(modified) = meta.modified().ok().and_then(|m| m.duration_since(UNIX_EPOCH).ok()) else { continue };
            let path = entry.path();
            let replay =
                path.file_stem().and_then(|s| Path::new(s).extension()).is_some_and(|x| x.eq_ignore_ascii_case("dvr"));
            self.clips.push(Video {
                path,
                game: game.unwrap_or("Other").to_owned(),
                kind: if replay { "clip" } else { "recording" },
                bytes: meta.len(),
                modified: modified.as_millis() as u64,
            });
        }
    }

    pub fn keys(&self) -> impl Iterator<Item = String> + '_ {
        self.clips.iter().map(Video::key)
    }

    fn visible(&mut self, status: &Mutex<Status>) {
        // Take the snapshot after the directory walk. No lock is held during disk access.
        let status = status.lock().unwrap().clone();
        self.clips.retain(|v| !v.busy(&status));
    }

    fn order(&mut self, limit: Option<usize>) {
        let newest = |a: &Video, b: &Video| b.modified.cmp(&a.modified).then_with(|| a.path.cmp(&b.path));
        if let Some(n) = limit.filter(|&n| self.clips.len() > n) {
            self.clips.select_nth_unstable_by(n, newest);
            self.clips.truncate(n);
        }
        self.clips.sort_unstable_by(newest);
    }

    fn gallery(
        mut self,
        cache: &Recordings,
        images: &Path,
        starred: impl Fn(&str) -> bool,
        probe: impl Fn(&Path) -> std::io::Result<bool>,
    ) -> Vec<ClipFile> {
        self.order(None);
        let mut known = thumbnails(images);
        // Only gallery requests share this lock. A second window can reuse the first one's
        // results even when they open at the same time.
        let mut previous = cache.0.lock().unwrap();
        let mut checked = HashMap::with_capacity(previous.len());
        let mut clips = Vec::with_capacity(self.clips.len());
        for video in self.clips {
            let key = video.key();
            let (thumb, seconds) = known.remove(&key).unzip();
            let mut unfinished = false;
            if video.kind == "recording" {
                if let Some(value) = previous.get(&key).copied().or_else(|| probe(&video.path).ok()) {
                    checked.insert(key.clone(), value);
                    unfinished = value;
                }
            }
            clips.push(ClipFile {
                name: video.path.file_name().unwrap().to_string_lossy().into_owned(),
                starred: starred(&video.path.to_string_lossy()),
                video,
                key,
                thumb,
                seconds,
                unfinished,
            });
        }
        *previous = checked;
        clips
    }
}

#[tauri::command]
pub async fn recent(app: AppHandle) -> Result<Recent, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let shared = app.state::<Shared>();
        let mut recent = scan(&shared.folder());
        recent.visible(&shared.status);
        recent.order(Some(RECENT));
        recent.games.sort_by_cached_key(|name| name.to_lowercase());
        recent
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn clips(app: AppHandle) -> Result<Vec<ClipFile>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let shared = app.state::<Shared>();
        let mut library = scan(&shared.folder());
        library.visible(&shared.status);
        let stars = app.state::<Stars>();
        library.gallery(
            &app.state::<Recordings>(),
            &shared.thumbnails,
            |s| stars.has(s),
            tape_core::mp4::repair::try_unfinished,
        )
    })
    .await
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::fs;
    use std::time::Duration;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str) -> Self {
            let folder = std::env::temp_dir().join(format!("tape-catalog-{}-{name}", std::process::id()));
            fs::create_dir(&folder).unwrap();
            Self(folder)
        }

        fn video(&self, name: &str, seconds: u64) -> PathBuf {
            // Match read_dir's native separators. The key includes the exact path bytes.
            let mut file = self.0.clone();
            file.extend(Path::new(name).components());
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            let out = fs::File::create(&file).unwrap();
            out.set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000 + seconds)).unwrap();
            file
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn recent_and_gallery_agree_on_order_and_busy_files() {
        let dir = Fixture::new("recent");
        dir.video("old.MP4", 0);
        dir.video("Desktop/test.DVR.mp4", 1);
        dir.video("Game/hidden/sub.mp4", 200);
        dir.video("Game/ignore.dvr.part", 201);
        fs::create_dir(dir.0.join("Game/folder.mp4")).unwrap();
        for i in 2..80 {
            dir.video(&format!("Game/{i}.DvR.MP4"), i / 2 + 1);
        }
        let mut status = Status::default();
        status.recording_path = Some(dir.video("Game/live.mp4", 100).display().to_string());
        status.finishing.push(dir.video("Game/busy.mp4", 101).display().to_string());
        let busy = Mutex::new(status);
        let mut recent = scan(&dir.0);
        assert_eq!(recent.games, ["Game"]);
        recent.visible(&busy);
        recent.order(Some(RECENT));
        let mut full = scan(&dir.0);
        full.visible(&busy);
        full.order(None);
        assert_eq!(full.clips.len(), 80);
        assert_eq!(full.clips.last().unwrap().game, "Other");
        assert_eq!(full.clips[0].kind, "clip");
        assert_eq!(recent.clips.len(), RECENT);
        assert!(recent.keys().eq(full.keys().take(RECENT)));
    }

    #[test]
    fn only_changed_recordings_need_another_header_read() {
        let dir = Fixture::new("cache");
        let video = dir.video("Game/movie.mp4", 3);
        dir.video("Game/replay.DVR.mp4", 2);
        let images = dir.0.join("thumbs");
        fs::create_dir(&images).unwrap();
        let cache = Recordings::default();
        let calls = Cell::new(0);
        let load = |star| {
            scan(&dir.0).gallery(
                &cache,
                &images,
                |_| star,
                |p| {
                    assert_eq!(p, video);
                    calls.set(calls.get() + 1);
                    Ok(fs::metadata(p)?.len() == 0)
                },
            )
        };
        let first = load(false);
        assert_eq!(first.len(), 2);
        assert!(first[0].unfinished);
        assert!(first[0].thumb.is_none());
        assert!(!first[0].starred);
        assert_eq!(first[0].key, crate::commands::clip_key(&video).unwrap());
        let thumb = images.join(format!("{}_4550.jpg", first[0].key));
        fs::write(&thumb, b"test").unwrap();
        let again = load(true);
        assert_eq!(calls.get(), 1);
        assert_eq!(again[0].thumb.as_ref(), Some(&thumb));
        assert_eq!(again[0].seconds, Some(4.55));
        assert!(again[0].starred);
        let json = serde_json::to_value(&again[0]).unwrap();
        assert_eq!(json["path"], video.display().to_string());
        assert_eq!(json["game"], "Game");
        assert_eq!(json["name"], "movie.mp4");
        assert_eq!(json["kind"], "recording");
        fs::write(&video, b"repaired").unwrap();
        let updated = load(false);
        assert_eq!(calls.get(), 2);
        assert!(!updated[0].unfinished);
        assert!(updated[0].thumb.is_none());
        assert_ne!(first[0].key, updated[0].key);
        fs::remove_file(&video).unwrap();
        assert_eq!(load(false).len(), 1);
        assert!(cache.0.lock().unwrap().is_empty());
    }

    #[test]
    fn temporarily_unreadable_recordings_are_retried() {
        let dir = Fixture::new("locked");
        dir.video("movie.mp4", 4);
        let cache = Recordings::default();
        let first =
            scan(&dir.0).gallery(&cache, &dir.0, |_| false, |_| Err(std::io::ErrorKind::PermissionDenied.into()));
        assert!(!first[0].unfinished);
        assert!(cache.0.lock().unwrap().is_empty());
        let next = scan(&dir.0).gallery(&cache, &dir.0, |_| false, |_| Ok(true));
        assert!(next[0].unfinished);
    }
}
