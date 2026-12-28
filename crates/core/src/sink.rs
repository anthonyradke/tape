//! Where encoded packets go. One encoder session feeds the replay ring and, when recording, the
//! file, so turning recording on costs nothing extra on the GPU.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::packet::{to_micros, AudioFormat, Packet, Tracks, VideoFormat, AAC_FRAME, AUDIO_RATE};
use crate::record::{Finished, Input, Recorder, Writer};
use crate::ring::{Ring, Snapshot};

/// The mixer trails the picture by 150 to 450 ms, plus the AAC encoder's delay.
pub const AUDIO_WAIT: Duration = Duration::from_millis(600);

pub struct Clip {
    pub tracks: Tracks,
    packets: Snapshot,
    /// Last video tick included, even when the picture hasn't changed for a while.
    end_us: i64,
    /// Where the clip before it ended, put back by `Sink::clip_failed` if this one isn't saved.
    pub previous_cut: Option<i64>,
    /// Where this clip ends.
    pub cut: i64,
}

impl Clip {
    /// Read the saved interval after releasing the capture lock.
    pub fn packets(&self) -> impl DoubleEndedIterator<Item = &Packet> {
        self.packets.iter()
    }

    pub fn write_to(&self, out: impl std::io::Write) -> std::io::Result<u64> {
        crate::mp4::write_clip_until(out, &self.tracks, self.packets(), Some(self.end_us))
    }

    /// Publish the complete file without replacing an existing movie. Concurrent
    /// saves race only for the final name. A retry doesn't rewrite the video.
    pub fn save_to(&self, path: &Path) -> std::io::Result<(PathBuf, u64)> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let (mut part, bytes) = crate::mp4::stage(path, ".DVR.part", |out| self.write_to(out))?;
        let mut candidate = path.to_path_buf();
        let mut number = 1;
        loop {
            match part.persist_noclobber(&candidate) {
                Ok(()) => return Ok((candidate, bytes)),
                Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    part = e.path;
                    number += 1;
                    candidate = crate::naming::numbered(path, number);
                }
                Err(e) => return Err(e.error),
            }
        }
    }
}

#[derive(Default)]
pub struct RecordingStats {
    pub path: Option<PathBuf>,
    pub bytes: u64,
    pub micros: i64,
}

struct Active {
    recorder: Recorder,
    started_us: i64,
}

/// Only the sound of frames already recorded may still go to this file.
struct AudioDrain {
    input: Input,
    end_us: i64,
    deadline: Instant,
}

struct Inner {
    audio: Vec<AudioFormat>,
    /// End of the last AAC frame on each track, even with the replay ring off.
    audio_end_us: Vec<i64>,
    draining: Vec<AudioDrain>,
    tracks: Option<Tracks>,
    ring: Ring,
    replay: bool,
    window: u32,
    active: Option<Active>,
    /// Waiting for the next keyframe to begin writing.
    pending: Option<PathBuf>,
    newest_video_us: i64,
    /// Files ended by a parameter change, finishing on threads of their own.
    finishing: Vec<Writer>,
    finished: Vec<Finished>,
    /// Recordings stopped by `end_recording`, likewise.
    ending: Vec<Writer>,
    ended: Vec<Finished>,
    failure: Option<String>,
}

impl Inner {
    fn end_recording(&mut self, now: Instant) -> Option<Writer> {
        self.pending = None;
        let active = self.active.take()?;
        let failed = active.recorder.failure().is_some();
        let (input, writer) = active.recorder.into_parts();
        if let Some(tracks) = &self.tracks {
            let end_us = self.newest_video_us + 1_000_000 / tracks.video.fps as i64;
            if !failed && self.audio_end_us.iter().any(|&us| us < end_us) {
                self.draining.push(AudioDrain { input, end_us, deadline: now + AUDIO_WAIT });
            }
        }
        Some(writer)
    }

    fn expire_audio(&mut self, now: Instant) {
        self.draining.retain(|d| now < d.deadline);
    }
}

pub struct Sink {
    inner: Mutex<Inner>,
    /// The video thread reads this and forces a keyframe, so a recording starts immediately.
    want_keyframe: AtomicBool,
    frames: AtomicU64,
    /// Times a recording's writer fell behind the disk, across every file.
    slow_disk: Arc<AtomicU64>,
}

impl Sink {
    pub fn new(replay: bool, seconds: u32) -> Arc<Sink> {
        Arc::new(Sink {
            inner: Mutex::new(Inner {
                audio: Vec::new(),
                audio_end_us: Vec::new(),
                draining: Vec::new(),
                tracks: None,
                ring: Ring::new(seconds),
                replay,
                window: seconds,
                active: None,
                pending: None,
                newest_video_us: 0,
                finishing: Vec::new(),
                finished: Vec::new(),
                ending: Vec::new(),
                ended: Vec::new(),
                failure: None,
            }),
            want_keyframe: AtomicBool::new(false),
            frames: AtomicU64::new(0),
            slow_disk: Arc::default(),
        })
    }

    pub fn take_keyframe_request(&self) -> bool {
        self.want_keyframe.swap(false, Ordering::Relaxed)
    }

    /// Times a recording's writer fell behind the disk so far.
    pub fn slow_disk_events(&self) -> u64 {
        self.slow_disk.load(Ordering::Relaxed)
    }

    /// Video ticks covered so far, including repeats held in the replay buffer.
    pub fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    pub fn set_replay(&self, on: bool, seconds: u32) {
        let mut s = self.inner.lock().unwrap();
        s.replay = on;
        s.window = seconds;
        s.ring.set_length(seconds);
        if !on {
            s.ring.clear();
        }
    }

    /// Most RAM the replay buffer may hold, whatever its length. None for no limit.
    pub fn set_memory_limit(&self, bytes: Option<usize>) {
        self.inner.lock().unwrap().ring.set_max_bytes(bytes);
    }

    /// The audio tracks of everything from here on.
    pub fn set_audio(&self, audio: Vec<AudioFormat>) {
        let mut s = self.inner.lock().unwrap();
        if s.audio == audio {
            return;
        }
        // Packets from a different set of tracks can't finish the old file.
        s.draining.clear();
        s.audio_end_us = vec![i64::MIN; audio.len()];
        s.audio = audio;
        // Video's next keyframe rebuilds the tracks with the new list.
        s.tracks = None;
        self.want_keyframe.store(true, Ordering::Relaxed);
    }

    /// Extend the last replay picture without another encoded sample. A recording
    /// still gets every frame, including while waiting for its first keyframe.
    pub fn hold_video(&self, pts: i64) -> bool {
        let mut s = self.inner.lock().unwrap();
        if !s.replay || s.active.is_some() || s.pending.is_some() || self.want_keyframe.load(Ordering::Relaxed) {
            return false;
        }
        let Some(tracks) = &s.tracks else { return false };
        let us = to_micros(pts, tracks.video.fps);
        s.newest_video_us = us;
        s.ring.hold_video(us);
        self.frames.fetch_add(1, Ordering::Relaxed);
        true
    }

    pub fn video(&self, format: &VideoFormat, pts: i64, key: bool, data: Vec<u8>) {
        let mut s = self.inner.lock().unwrap();
        let s = &mut *s;
        self.frames.fetch_add(1, Ordering::Relaxed);
        let changed = s.tracks.as_ref().is_none_or(|t| t.video != *format || t.audio != s.audio);
        if changed {
            if !key {
                return; // nothing can start before a keyframe
            }
            // The old tracks still describe the last picture here. A video-only
            // format change leaves the same mixer feeding the tail of this part.
            if s.active.is_some() {
                let writer = s.end_recording(Instant::now()).unwrap();
                s.pending = Some(continued(writer.path()));
                s.finishing.push(writer);
            }
            s.tracks = Some(Tracks { video: format.clone(), audio: s.audio.clone() });
            s.ring.clear();
        }
        let tracks = s.tracks.as_ref().unwrap();
        let packet = Packet { track: 0, pts, key, data: Arc::new(data) };
        let us = packet.micros(format.fps);
        s.newest_video_us = us;

        if key {
            if let Some(path) = s.pending.take() {
                // Only starts the writer's thread. The file is opened there, since this holds the
                // lock every other track and monitor control waits on.
                match Recorder::start_counting(&path, tracks, self.slow_disk.clone()) {
                    Ok(recorder) => s.active = Some(Active { recorder, started_us: us }),
                    Err(e) => s.failure = Some(e),
                }
            }
        }
        if let Some(active) = &s.active {
            active.recorder.push(packet.clone());
        }
        if s.replay {
            s.ring.push(packet, tracks);
        }
    }

    pub fn audio(&self, track: usize, pts: i64, data: Vec<u8>) {
        let mut s = self.inner.lock().unwrap();
        let s = &mut *s;
        let Some(tracks) = &s.tracks else { return };
        if track >= tracks.audio.len() {
            return;
        }
        let packet = Packet { track: track as u8 + 1, pts, key: true, data: Arc::new(data) };
        s.audio_end_us[track] = to_micros(pts + AAC_FRAME as i64, AUDIO_RATE);
        if !s.draining.is_empty() {
            let now = Instant::now();
            let us = packet.micros(AUDIO_RATE);
            s.draining.retain(|d| {
                if now >= d.deadline {
                    return false;
                }
                if us < d.end_us {
                    d.input.push(packet.clone());
                }
                s.audio_end_us.iter().any(|&end| end < d.end_us)
            });
        }
        if let Some(active) = &s.active {
            active.recorder.push(packet.clone());
        }
        if s.replay {
            s.ring.push(packet, tracks);
        }
    }

    pub fn start_recording(&self, path: PathBuf) {
        let mut s = self.inner.lock().unwrap();
        if s.active.is_none() {
            s.pending = Some(path);
            self.want_keyframe.store(true, Ordering::Relaxed);
        }
    }

    /// Stops the recording and waits for it to be finished. Also waits for files a parameter
    /// change or `end_recording` ended, so none is left unfinished when the engine stops; those are
    /// reported by `take_finished` and `take_ended`.
    pub fn stop_recording(&self) -> Option<Finished> {
        let (active, finishing, ending, until) = {
            let mut s = self.inner.lock().unwrap();
            let now = Instant::now();
            (s.end_recording(now), std::mem::take(&mut s.finishing), std::mem::take(&mut s.ending), now + AUDIO_WAIT)
        };
        // Shutdown keeps the mixer running, but never waits indefinitely for a driver.
        loop {
            let mut s = self.inner.lock().unwrap();
            let now = Instant::now();
            s.expire_audio(now);
            if s.draining.is_empty() || now >= until {
                break;
            }
            drop(s);
            std::thread::sleep(Duration::from_millis(5));
        }
        // Outside the lock: finishing a long recording takes a moment, and capture runs throughout.
        let done: Vec<Finished> = finishing.into_iter().map(Writer::join).collect();
        let ended: Vec<Finished> = ending.into_iter().map(Writer::join).collect();
        {
            let mut s = self.inner.lock().unwrap();
            s.finished.extend(done);
            s.ended.extend(ended);
        }
        active.map(Writer::join)
    }

    /// Stops the recording without waiting: the queue drains and the index is written on a thread
    /// of its own, which on a slow disk can take far longer than the engine may go without
    /// reporting. `take_ended` hands it over once it's done. False if nothing was recording.
    pub fn end_recording(&self) -> bool {
        let mut s = self.inner.lock().unwrap();
        let Some(writer) = s.end_recording(Instant::now()) else { return false };
        s.ending.push(writer);
        true
    }

    /// Whether a stopped recording still needs the mixer. A stalled source can't hold it open.
    pub fn draining_audio(&self) -> bool {
        let mut s = self.inner.lock().unwrap();
        s.expire_audio(Instant::now());
        !s.draining.is_empty()
    }

    /// Recordings `end_recording` stopped that are finished now.
    pub fn take_ended(&self) -> Vec<Finished> {
        let mut s = self.inner.lock().unwrap();
        let s = &mut *s;
        s.expire_audio(Instant::now());
        take_done(&mut s.ending, &mut s.ended)
    }

    /// Files still being finished, split or stopped. Nothing else may touch them yet.
    pub fn finishing_paths(&self) -> Vec<PathBuf> {
        let s = self.inner.lock().unwrap();
        s.finishing.iter().chain(&s.ending).map(|w| w.path().to_path_buf()).collect()
    }

    /// A marker at the newest frame of the recording, which the file gets as a chapter. Returns
    /// how far into the file it is, or None when nothing is being written yet (or at all).
    pub fn add_marker(&self) -> Option<f64> {
        let s = self.inner.lock().unwrap();
        let active = s.active.as_ref()?;
        active.recorder.mark(s.newest_video_us);
        Some((s.newest_video_us - active.started_us) as f64 / 1e6)
    }

    pub fn is_recording(&self) -> bool {
        let s = self.inner.lock().unwrap();
        s.active.is_some() || s.pending.is_some()
    }

    pub fn recording_stats(&self) -> RecordingStats {
        let s = self.inner.lock().unwrap();
        match &s.active {
            Some(a) => RecordingStats {
                path: Some(a.recorder.path().to_path_buf()),
                bytes: a.recorder.bytes(),
                micros: s.newest_video_us - a.started_us,
            },
            None => RecordingStats { path: s.pending.clone(), bytes: 0, micros: 0 },
        }
    }

    /// Files finished by a parameter change since the last call. One still finishing comes in a
    /// later call.
    pub fn take_finished(&self) -> Vec<Finished> {
        let mut s = self.inner.lock().unwrap();
        let s = &mut *s;
        s.expire_audio(Instant::now());
        take_done(&mut s.finishing, &mut s.finished)
    }

    /// A problem with the current recording, if any.
    pub fn take_failure(&self) -> Option<String> {
        let mut s = self.inner.lock().unwrap();
        s.failure.take().or_else(|| s.active.as_ref().and_then(|a| a.recorder.failure()))
    }

    /// Up to the newest `seconds`, starting where the last clip ended if that's more recent.
    pub fn clip(&self, seconds: u32) -> Option<Clip> {
        let end = self.clip_end();
        self.clip_until(seconds, end)
    }

    /// Fixes where a clip saved now ends: the newest frame. Clips start on keyframes, so this
    /// asks for one right after it, for the next clip to pick up from.
    pub fn clip_end(&self) -> i64 {
        let s = self.inner.lock().unwrap();
        self.want_keyframe.store(true, Ordering::Relaxed);
        s.ring.newest_video_us()
    }

    /// Whether the sound for a clip ending at `end` is all in. Until then the clip would end in
    /// silence and the next would start without what was missing.
    pub fn audio_caught_up(&self, end: i64) -> bool {
        let s = self.inner.lock().unwrap();
        let tracks = s.tracks.as_ref().map_or(0, |t| t.audio.len());
        s.ring.audio_reached(end, tracks)
    }

    /// The clip of up to `seconds` ending at `end` (from `clip_end`), starting where the last
    /// clip ended if that's more recent.
    pub fn clip_until(&self, seconds: u32, end: i64) -> Option<Clip> {
        let mut s = self.inner.lock().unwrap();
        let packets = s.ring.freeze_until(seconds, end)?;
        let tracks = s.tracks.clone()?;
        let previous_cut = s.ring.cut_to(end);
        let cut = s.ring.cut_us().unwrap_or(end);
        Some(Clip { tracks, packets, end_us: end, previous_cut, cut })
    }

    /// Puts the footage of a clip that wasn't saved back in reach of the next one, unless a later
    /// clip has been taken since.
    pub fn clip_failed(&self, clip: &Clip) {
        self.inner.lock().unwrap().ring.restore_cut(clip.previous_cut, clip.cut);
    }

    pub fn replay_seconds(&self) -> f64 {
        let s = self.inner.lock().unwrap();
        s.ring.seconds(s.window)
    }

    /// Seconds a clip saved right now would hold.
    pub fn clip_seconds(&self) -> f64 {
        let s = self.inner.lock().unwrap();
        s.ring.clip_seconds(s.window)
    }

    pub fn replay_bytes(&self) -> usize {
        self.inner.lock().unwrap().ring.bytes()
    }
}

/// What `finished` holds plus the threads in `running` that are done. Joining those is immediate.
fn take_done(running: &mut Vec<Writer>, finished: &mut Vec<Finished>) -> Vec<Finished> {
    let (done, still): (Vec<_>, Vec<_>) = std::mem::take(running).into_iter().partition(Writer::is_finished);
    *running = still;
    let mut out = std::mem::take(finished);
    out.extend(done.into_iter().map(Writer::join));
    out
}

/// "name.mp4" -> "name part 2.mp4", counting up from an existing "part N".
pub fn continued(path: &std::path::Path) -> PathBuf {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let (base, part) = match stem.rsplit_once(" part ") {
        Some((base, n)) if n.parse::<u32>().is_ok() => (base.to_string(), n.parse::<u32>().unwrap() + 1),
        _ => (stem, 2),
    };
    path.with_file_name(format!("{base} part {part}.mp4"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::Codec;

    fn format(config: u8) -> VideoFormat {
        VideoFormat { codec: Codec::H264, width: 16, height: 16, fps: 10, config: vec![config] }
    }

    #[test]
    fn drops_video_until_a_keyframe() {
        let sink = Sink::new(true, 10);
        sink.video(&format(1), 0, false, vec![1]);
        assert!(sink.clip(10).is_none());
        sink.video(&format(1), 1, true, vec![1]);
        assert_eq!(sink.clip(10).unwrap().packets().count(), 1);
    }

    #[test]
    fn audio_before_video_is_ignored() {
        let sink = Sink::new(true, 10);
        sink.set_audio(vec![AudioFormat { name: "a".into(), asc: vec![] }]);
        sink.audio(0, 0, vec![1]);
        assert!(sink.clip(10).is_none());
    }

    #[test]
    fn format_change_clears_the_ring() {
        let sink = Sink::new(true, 10);
        sink.video(&format(1), 0, true, vec![1]);
        sink.video(&format(1), 1, false, vec![1]);
        sink.video(&format(2), 2, true, vec![1]);
        assert_eq!(sink.clip(10).unwrap().packets().count(), 1);
    }

    #[test]
    fn a_clip_asks_for_a_keyframe_and_the_next_starts_there() {
        let sink = Sink::new(true, 10);
        sink.video(&format(1), 0, true, vec![1]);
        for pts in 1..30 {
            sink.video(&format(1), pts, false, vec![1]);
        }
        let first = sink.clip(10).unwrap();
        assert_eq!(first.packets().count(), 30);
        assert!(sink.take_keyframe_request());
        assert!(sink.clip(10).is_none());
        sink.video(&format(1), 30, true, vec![1]);
        for pts in 31..50 {
            sink.video(&format(1), pts, false, vec![1]);
        }
        let second = sink.clip(10).unwrap();
        assert_eq!(second.packets().next().unwrap().pts, 30);
        assert_eq!(second.packets().count(), 20);
    }

    #[test]
    fn holding_a_still_image_advances_replay_until_the_next_keyframe_request() {
        let sink = Sink::new(true, 10);
        assert!(!sink.hold_video(0));
        sink.video(&format(1), 0, true, vec![1]);
        for pts in 1..20 {
            assert!(sink.hold_video(pts));
        }
        assert_eq!(sink.frames(), 20);
        assert_eq!(sink.replay_bytes(), 1);
        assert_eq!(sink.clip_seconds(), 1.9);
        let end = sink.clip_end();
        assert_eq!(end, 1_900_000);
        assert!(!sink.hold_video(20));
        assert!(sink.take_keyframe_request());
        sink.video(&format(1), 20, true, vec![2]);
        assert!(sink.hold_video(39));
        let first = sink.clip_until(10, end).unwrap();
        assert_eq!(first.packets().count(), 1);
        assert_eq!(first.packets().next().unwrap().pts, 0);
        let second = sink.clip(10).unwrap();
        assert_eq!(second.packets().count(), 1);
        assert_eq!(second.packets().next().unwrap().pts, 20);
    }

    #[test]
    fn simultaneous_saves_keep_their_own_movies_and_never_replace_another() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("game.DVR.mp4");
        std::fs::write(&path, b"earlier movie").unwrap();
        std::fs::write(path.with_extension("part"), b"another save").unwrap();
        let save = |tag| {
            let sink = Sink::new(true, 10);
            sink.video(&format(1), 0, true, vec![tag; 32]);
            let clip = sink.clip(10).unwrap();
            let (saved, bytes) = clip.save_to(&path).unwrap();
            let contents = std::fs::read(&saved).unwrap();
            assert_eq!(contents.len() as u64, bytes);
            assert!(contents.ends_with(&[tag; 32]));
            saved
        };
        let mut files = std::thread::scope(|scope| {
            let first = scope.spawn(|| save(42));
            let second = save(43);
            [first.join().unwrap(), second]
        });
        files.sort();
        assert_eq!(files, [dir.path().join("game (2).DVR.mp4"), dir.path().join("game (3).DVR.mp4")]);
        assert_eq!(std::fs::read(&path).unwrap(), b"earlier movie");
        assert_eq!(std::fs::read(path.with_extension("part")).unwrap(), b"another save");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 4);
    }

    #[test]
    fn a_failed_clip_can_be_saved_again() {
        let sink = Sink::new(true, 10);
        sink.video(&format(1), 0, true, vec![1]);
        let clip = sink.clip(10).unwrap();
        assert!(sink.clip(10).is_none());
        sink.clip_failed(&clip);
        assert_eq!(sink.clip(10).unwrap().packets().count(), 1);
    }

    #[test]
    fn replay_off_keeps_nothing_in_ram() {
        let sink = Sink::new(false, 10);
        sink.video(&format(1), 0, true, vec![0; 1000]);
        assert_eq!(sink.replay_bytes(), 0);
    }

    #[test]
    fn starting_a_recording_asks_for_a_keyframe() {
        let sink = Sink::new(false, 10);
        assert!(!sink.take_keyframe_request());
        sink.start_recording(std::env::temp_dir().join("tape-unused.mp4"));
        assert!(sink.take_keyframe_request());
        assert!(!sink.take_keyframe_request());
        assert!(sink.is_recording());
        assert!(sink.stop_recording().is_none());
        assert!(!sink.is_recording());
    }

    #[test]
    fn capture_keeps_running_while_a_recording_finishes() {
        let dir = std::env::temp_dir().join(format!("tape-sink-{}", std::process::id()));
        let sink = Sink::new(true, 10);
        sink.video(&format(1), 0, true, vec![0; 100]);
        sink.start_recording(dir.join("a.mp4"));
        assert!(sink.take_keyframe_request());
        assert!(!sink.hold_video(1));
        sink.video(&format(1), 1, true, vec![0; 100]);
        assert!(sink.is_recording());
        assert!(!sink.hold_video(2));
        let finished = sink.stop_recording().unwrap();
        assert!(finished.error.is_none(), "{:?}", finished.error);
        // The lock is free: another frame goes straight in.
        assert!(sink.hold_video(2));
        assert_eq!(sink.frames(), 3);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_recording_that_cant_be_created_fails_without_stopping_capture() {
        let dir = std::env::temp_dir().join(format!("tape-sink-unopened-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("file"), b"x").unwrap();
        let path = dir.join("file").join("game.mp4");
        let sink = Sink::new(true, 10);
        sink.start_recording(path.clone());
        sink.video(&format(1), 0, true, vec![0; 100]);
        let mut failure = None;
        for _ in 0..500 {
            failure = sink.take_failure();
            if failure.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(failure.is_some_and(|m| m.contains("can't create")));
        sink.video(&format(1), 1, false, vec![0; 100]);
        assert_eq!(sink.clip(10).unwrap().packets().count(), 2);
        let finished = sink.stop_recording().unwrap();
        assert_eq!((finished.path, finished.bytes), (path, 0));
        assert!(finished.error.is_some());
        assert!(!sink.is_recording());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn audio_format() -> Vec<AudioFormat> {
        vec![AudioFormat { name: "a".into(), asc: vec![] }]
    }

    #[test]
    fn a_clip_ends_where_the_save_was_asked_for() {
        let sink = Sink::new(true, 10);
        sink.set_audio(audio_format());
        for pts in 0..30 {
            sink.video(&format(1), pts, pts == 0, vec![1]);
        }
        // Audio trails the video by 150 ms, as it comes out of the mixer.
        for n in 0..(2_750 * 48 / 1024) {
            sink.audio(0, n * 1024, vec![2]);
        }
        let end = sink.clip_end();
        assert!(sink.take_keyframe_request());
        assert!(!sink.audio_caught_up(end));
        // Capture goes on while the save waits for the sound.
        for pts in 30..35 {
            sink.video(&format(1), pts, pts == 30, vec![1]);
        }
        for n in (2_750 * 48 / 1024)..(3_200 * 48 / 1024) {
            sink.audio(0, n * 1024, vec![2]);
        }
        assert!(sink.audio_caught_up(end));
        let clip = sink.clip_until(10, end).unwrap();
        let video: Vec<i64> = clip.packets().filter(|p| p.track == 0).map(|p| p.pts).collect();
        assert_eq!(video, (0..30).collect::<Vec<_>>());
        let last_audio = clip.packets().rfind(|p| p.track == 1).unwrap();
        assert!(last_audio.micros(48_000) < 3_000_000 && last_audio.micros(48_000) + 21_334 >= 3_000_000);
    }

    #[test]
    fn with_no_audio_tracks_there_is_nothing_to_wait_for() {
        let sink = Sink::new(true, 10);
        sink.video(&format(1), 0, true, vec![1]);
        assert!(sink.audio_caught_up(sink.clip_end()));
    }

    #[test]
    fn an_older_save_failing_does_not_undo_a_newer_one() {
        let sink = Sink::new(true, 60);
        for pts in 0..30 {
            sink.video(&format(1), pts, pts % 10 == 0, vec![1]);
        }
        let a = sink.clip(60).unwrap();
        for pts in 30..60 {
            sink.video(&format(1), pts, pts % 10 == 0, vec![1]);
        }
        let b = sink.clip(60).unwrap();
        assert_eq!(b.packets().next().unwrap().pts, 30);
        sink.clip_failed(&a);
        for pts in 60..90 {
            sink.video(&format(1), pts, pts % 10 == 0, vec![1]);
        }
        let c = sink.clip(60).unwrap();
        assert_eq!(c.packets().next().unwrap().pts, 60, "the clip after B must not repeat it");
    }

    fn wait_finished(sink: &Sink) -> Vec<Finished> {
        for _ in 0..500 {
            let done = sink.take_finished();
            if !done.is_empty() {
                return done;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("the split file never finished");
    }

    #[test]
    fn a_split_recording_finishes_without_holding_up_capture() {
        let dir = std::env::temp_dir().join(format!("tape-sink-split-{}", std::process::id()));
        let sink = Sink::new(false, 10);
        sink.start_recording(dir.join("game.mp4"));
        sink.video(&format(1), 0, true, vec![0; 100]);
        sink.video(&format(1), 1, false, vec![0; 100]);
        sink.video(&format(2), 2, true, vec![0; 100]);
        sink.video(&format(2), 3, false, vec![0; 100]);
        let done = wait_finished(&sink);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].path, dir.join("game.mp4"));
        assert!(done[0].error.is_none() && done[0].bytes > 0, "{:?}", done[0]);
        assert_eq!(sink.recording_stats().path, Some(dir.join("game part 2.mp4")));
        let last = sink.stop_recording().unwrap();
        assert!(last.error.is_none() && last.bytes > 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn chapters_of(path: &Path) -> Vec<(f64, String)> {
        let data = std::fs::read(path).unwrap();
        let at = data.windows(4).rposition(|w| w == b"moov").unwrap() - 4;
        let size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
        crate::mp4::chapters::from_moov(&data[at..at + size])
    }

    #[test]
    fn markers_go_in_the_file_they_were_set_in() {
        let dir = std::env::temp_dir().join(format!("tape-sink-markers-{}", std::process::id()));
        let sink = Sink::new(false, 10);
        assert!(sink.add_marker().is_none(), "nothing is being recorded");
        sink.start_recording(dir.join("game.mp4"));
        assert!(sink.add_marker().is_none(), "the file hasn't started yet");
        // 10 fps: frame 10 is 1 s in.
        for pts in 10..40 {
            sink.video(&format(1), pts, pts == 10, vec![0; 100]);
            if pts == 25 {
                assert_eq!(sink.add_marker(), Some(1.5));
            }
        }
        // A parameter change splits the file at frame 40; the next part's markers count from there.
        for pts in 40..80 {
            sink.video(&format(2), pts, pts == 40, vec![0; 100]);
            if pts == 45 || pts == 70 {
                sink.add_marker();
            }
        }
        let first = wait_finished(&sink).remove(0);
        let last = sink.stop_recording().unwrap();
        assert_eq!(chapters_of(&first.path), vec![(1.5, "Marker 1".to_string())]);
        assert_eq!(chapters_of(&last.path), vec![(0.5, "Marker 1".to_string()), (3.0, "Marker 2".to_string())]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stopping_waits_for_a_split_file_still_finishing() {
        let dir = std::env::temp_dir().join(format!("tape-sink-split-stop-{}", std::process::id()));
        let sink = Sink::new(false, 10);
        sink.start_recording(dir.join("game.mp4"));
        sink.video(&format(1), 0, true, vec![0; 100]);
        sink.video(&format(2), 1, true, vec![0; 100]);
        sink.stop_recording().unwrap();
        let done = sink.take_finished();
        assert_eq!(done.len(), 1, "stop_recording must have joined the split file");
        assert!(std::fs::metadata(&done[0].path).unwrap().len() >= done[0].bytes);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn wait_ended(sink: &Sink) -> Vec<Finished> {
        for _ in 0..500 {
            let done = sink.take_ended();
            if !done.is_empty() {
                return done;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("the stopped recording never finished");
    }

    #[test]
    fn ending_a_recording_finishes_it_in_the_background() {
        let dir = std::env::temp_dir().join(format!("tape-sink-end-{}", std::process::id()));
        let sink = Sink::new(false, 10);
        assert!(!sink.end_recording(), "nothing was recording");
        sink.start_recording(dir.join("game.mp4"));
        for pts in 0..20 {
            sink.video(&format(1), pts, pts % 10 == 0, vec![0; 100]);
        }
        assert!(sink.end_recording());
        assert!(!sink.is_recording());
        assert!(!sink.draining_audio(), "a video-only file has no mixer to wait for");
        let done = wait_ended(&sink);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].path, dir.join("game.mp4"));
        assert!(done[0].error.is_none() && done[0].bytes > 0, "{:?}", done[0]);
        assert!(!crate::mp4::repair::unfinished(&done[0].path));
        assert!(sink.finishing_paths().is_empty());
        assert!(sink.take_finished().is_empty(), "a stopped recording isn't a split part");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_stop_keeps_each_tracks_last_aac_frame_across_a_quick_restart() {
        let dir = std::env::temp_dir().join(format!("tape-sink-drain-{}", std::process::id()));
        let sink = Sink::new(false, 10);
        sink.set_audio([audio_format(), audio_format()].concat());
        let first = dir.join("first.mp4");
        sink.start_recording(first.clone());
        for pts in 0..10 {
            sink.video(&format(1), pts, pts == 0, vec![0x11; 32]);
        }
        for track in 0..2 {
            sink.audio(track, 26 * 1024, vec![0x22; 32]);
        }
        assert!(sink.end_recording());
        assert!(!sink.is_recording());
        assert!(sink.draining_audio());
        assert_eq!(sink.finishing_paths(), vec![first.clone()]);
        assert!(sink.add_marker().is_none());

        let second = dir.join("second.mp4");
        sink.start_recording(second.clone());
        sink.video(&format(1), 10, true, vec![0x33; 32]);
        // The first file ends at sample 48000. The AAC frame starting at 47104 straddles it.
        sink.audio(0, 47_104, vec![0x44; 32]);
        assert!(sink.draining_audio(), "the mic is still behind");
        sink.audio(0, 48_128, vec![0x55; 32]);
        sink.audio(1, 47_104, vec![0x66; 32]);
        assert!(!sink.draining_audio());
        assert!(sink.is_recording());
        assert_eq!(sink.replay_bytes(), 0);
        for track in 0..2 {
            sink.audio(track, 52_224, vec![0x77; 32]);
        }
        assert!(sink.end_recording());
        assert!(!sink.draining_audio(), "both tracks already cover the last picture");
        sink.stop_recording();
        let done = sink.take_ended();
        assert_eq!(done.len(), 2);
        assert!(done.iter().all(|f| f.error.is_none()), "{done:?}");
        let contains = |bytes: &[u8], tag| bytes.windows(32).any(|w| w == [tag; 32]);
        let a = std::fs::read(first).unwrap();
        let b = std::fs::read(second).unwrap();
        for tag in [0x11, 0x22, 0x44, 0x66] {
            assert!(contains(&a, tag) && !contains(&b, tag), "{tag:x}");
        }
        for tag in [0x33, 0x55, 0x77] {
            assert!(contains(&b, tag) && !contains(&a, tag), "{tag:x}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn changing_video_format_sends_delayed_audio_to_the_right_part() {
        let dir = std::env::temp_dir().join(format!("tape-audio-split-{}", std::process::id()));
        let sink = Sink::new(false, 10);
        sink.set_audio(audio_format());
        sink.start_recording(dir.join("game.mp4"));
        sink.video(&format(1), 9, true, vec![1; 32]);
        sink.video(&format(2), 10, true, vec![2; 32]);
        assert!(sink.draining_audio() && sink.is_recording());
        sink.audio(0, 47_104, vec![0x44; 32]);
        assert!(!sink.draining_audio());
        sink.audio(0, 52_224, vec![0x55; 32]);
        let second = sink.stop_recording().unwrap();
        let first = sink.take_finished().pop().unwrap();
        let a = std::fs::read(first.path).unwrap();
        let b = std::fs::read(second.path).unwrap();
        assert!(a.windows(32).any(|w| w == [0x44; 32]) && !a.windows(32).any(|w| w == [0x55; 32]));
        assert!(b.windows(32).any(|w| w == [0x55; 32]) && !b.windows(32).any(|w| w == [0x44; 32]));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_stalled_mixer_releases_the_writer_at_the_deadline() {
        let dir = std::env::temp_dir().join(format!("tape-sink-stalled-{}", std::process::id()));
        let sink = Sink::new(true, 10);
        sink.set_audio(audio_format());
        sink.start_recording(dir.join("stalled.mp4"));
        sink.video(&format(1), 0, true, vec![0; 100]);
        let now = Instant::now();
        {
            let mut s = sink.inner.lock().unwrap();
            let writer = s.end_recording(now).unwrap();
            s.ending.push(writer);
            s.expire_audio(now + AUDIO_WAIT - Duration::from_nanos(1));
            assert_eq!(s.draining.len(), 1);
            s.expire_audio(now + AUDIO_WAIT);
            assert!(s.draining.is_empty());
        }
        sink.audio(0, 0, vec![0x88; 32]);
        assert_eq!(sink.clip(10).unwrap().packets().count(), 2, "the ring still gets the sound");
        sink.stop_recording();
        let done = sink.take_ended().remove(0);
        assert!(done.error.is_none() && done.bytes > 0, "{done:?}");
        assert!(!std::fs::read(done.path).unwrap().windows(32).any(|w| w == [0x88; 32]));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stopping_waits_for_an_ended_recording_too() {
        let dir = std::env::temp_dir().join(format!("tape-sink-end-stop-{}", std::process::id()));
        let sink = Sink::new(false, 10);
        sink.start_recording(dir.join("game.mp4"));
        sink.video(&format(1), 0, true, vec![0; 100]);
        sink.end_recording();
        assert!(sink.stop_recording().is_none());
        let done = sink.take_ended();
        assert_eq!(done.len(), 1, "stop_recording must have joined the ended recording");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn names_continuation_files() {
        assert_eq!(continued(Path::new("a/game.mp4")), Path::new("a/game part 2.mp4"));
        assert_eq!(continued(Path::new("a/game part 2.mp4")), Path::new("a/game part 3.mp4"));
    }
}
