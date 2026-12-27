//! Writes one recording on its own thread, so a slow disk can never stall capture. The file is
//! opened there too: creating one can take seconds when a drive has to spin up.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;

use crate::mp4::Mp4Writer;
use crate::packet::{Packet, Tracks};

/// About 30 s of packets at 60 fps with two audio tracks.
const QUEUE: usize = 4096;
const FILE_BUFFER: usize = 1 << 20;

/// Counts the times the writer falls behind: once each time the packets waiting pass `high`, and
/// not again until they're back down to `low`, so one slow stretch counts once.
struct Backlog {
    waiting: AtomicUsize,
    behind: AtomicBool,
    high: usize,
    low: usize,
    events: Arc<AtomicU64>,
}

impl Backlog {
    fn new(high: usize, low: usize, events: Arc<AtomicU64>) -> Self {
        Backlog { waiting: AtomicUsize::new(0), behind: AtomicBool::new(false), high, low, events }
    }

    fn queued(&self) {
        let waiting = self.waiting.fetch_add(1, Ordering::Relaxed) + 1;
        if waiting >= self.high && !self.behind.swap(true, Ordering::Relaxed) {
            self.events.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// One packet less waiting: written, or never queued after all.
    fn done(&self) {
        let waiting = self.waiting.fetch_sub(1, Ordering::Relaxed).saturating_sub(1);
        if waiting <= self.low {
            self.behind.store(false, Ordering::Relaxed);
        }
    }

    /// The queue overflowed, which always counts.
    fn overflowed(&self) {
        self.behind.store(true, Ordering::Relaxed);
        self.events.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Debug)]
pub struct Finished {
    pub path: PathBuf,
    pub bytes: u64,
    pub error: Option<String>,
}

pub struct Recorder {
    input: Input,
    writer: Writer,
    /// Engine times of markers, handed to the writer when it finishes.
    markers: Arc<Mutex<Vec<i64>>>,
}

/// Dropping the input tells the writer to drain its queue and finish the file.
pub(crate) struct Input {
    tx: SyncSender<Packet>,
    failed: Arc<Mutex<Option<String>>>,
    overflowed: AtomicBool,
    backlog: Arc<Backlog>,
}

pub(crate) struct Writer {
    thread: JoinHandle<Finished>,
    requested: PathBuf,
    alternate: Arc<OnceLock<PathBuf>>,
    bytes: Arc<AtomicU64>,
}

/// Reserve the name on the writer thread. Even a check for an existing file can wait
/// on a sleeping drive, and a separate check and create could truncate another recording.
fn open(path: &Path, alternate: &OnceLock<PathBuf>, tracks: &Tracks) -> Result<Mp4Writer<BufWriter<File>>, String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("can't create {}: {e}", dir.display()))?;
    }
    let mut candidate = path.to_path_buf();
    let mut number = 1;
    let file = loop {
        match File::create_new(&candidate) {
            Ok(file) => break file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                number += 1;
                candidate = crate::naming::numbered(path, number);
            }
            Err(e) => return Err(format!("can't create {}: {e}", candidate.display())),
        }
    };
    if number > 1 {
        let _ = alternate.set(candidate);
    }
    let path = alternate.get().map_or(path, PathBuf::as_path);
    Mp4Writer::new(BufWriter::with_capacity(FILE_BUFFER, file), tracks).map_err(|e| format!("can't write {}: {e}", path.display()))
}

impl Recorder {
    /// Returns without touching the disk. A file that can't be opened shows up in `failure`, and
    /// in what `finish` returns.
    pub fn start(path: &Path, tracks: &Tracks) -> Result<Recorder, String> {
        Recorder::start_counting(path, tracks, Arc::default())
    }

    /// `start`, adding to `slow_disk` each time the disk falls well behind.
    pub fn start_counting(path: &Path, tracks: &Tracks, slow_disk: Arc<AtomicU64>) -> Result<Recorder, String> {
        let (tx, rx) = sync_channel::<Packet>(QUEUE);
        let bytes = Arc::new(AtomicU64::new(0));
        let failed = Arc::new(Mutex::new(None));
        let tracks = tracks.clone();
        let backlog = Arc::new(Backlog::new(QUEUE / 2, QUEUE / 4, slow_disk));
        let markers = Arc::new(Mutex::new(Vec::new()));
        let alternate = Arc::new(OnceLock::new());
        let chosen = alternate.clone();
        let (b, f, p, waiting, m) = (bytes.clone(), failed.clone(), path.to_path_buf(), backlog.clone(), markers.clone());
        let thread = std::thread::Builder::new()
            .name("recording".into())
            .spawn(move || {
                let opened = open(&p, &chosen, &tracks);
                let p = chosen.get().cloned().unwrap_or(p);
                let mut writer = match opened {
                    Ok(writer) => writer,
                    Err(message) => {
                        *f.lock().unwrap() = Some(message.clone());
                        // Keep draining until the recording is stopped, so the queue never fills.
                        while rx.recv().is_ok() {
                            waiting.done();
                        }
                        return Finished { path: p, bytes: 0, error: Some(message) };
                    }
                };
                let mut error = None;
                let mut synced = 0;
                let mut sync_error = None;
                while let Ok(packet) = rx.recv() {
                    waiting.done();
                    if error.is_some() {
                        continue; // keep draining so the sender never blocks
                    }
                    let timescale = tracks.timescale(packet.track);
                    if let Err(e) = writer.push(&packet, timescale) {
                        let message = format!("recording stopped, write failed: {e}");
                        *f.lock().unwrap() = Some(message.clone());
                        error = Some(message);
                    }
                    let written = writer.bytes();
                    b.store(written, Ordering::Relaxed);
                    // Each fragment goes to the disk as it's finished, or a power cut could take
                    // far more than the last one. Failing at that doesn't end the recording: some
                    // network and virtual drives can't do it, and what they hold still plays.
                    if error.is_none() && sync_error.is_none() && written > synced {
                        synced = written;
                        if let Err(e) = writer.sync_with(|out| out.get_ref().sync_data()) {
                            sync_error = Some(format!("the disk reported a problem during the recording, part of it may be damaged: {e}"));
                        }
                    }
                }
                // After a write failure the file is left as it is: the fragments already on disk
                // play as a fragmented MP4, and finishing would hide them behind an index that
                // points at the wrong bytes.
                if error.is_some() {
                    return Finished { path: p, bytes: writer.bytes(), error };
                }
                // Read after finishing: the last fragment is only written then, and a recording
                // shorter than a fragment has nothing on disk before it.
                let written = writer.bytes();
                writer.set_markers(m.lock().unwrap().clone());
                match writer.finish_with(|out| {
                    out.flush()?;
                    out.get_ref().sync_data()
                }) {
                    // The queue can overflow on the last audio packets, after the engine has
                    // stopped polling this recorder for failures.
                    Ok((_, size)) => Finished { path: p, bytes: size, error: sync_error.or_else(|| f.lock().unwrap().take()) },
                    Err(e) => {
                        let error = Some(format!("couldn't finish {}: {e}", p.display()));
                        Finished { path: p, bytes: written, error }
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Recorder {
            input: Input { tx, failed, overflowed: AtomicBool::new(false), backlog },
            writer: Writer { thread, requested: path.to_path_buf(), alternate, bytes },
            markers,
        })
    }

    pub fn path(&self) -> &Path {
        self.writer.path()
    }

    pub fn bytes(&self) -> u64 {
        self.writer.bytes.load(Ordering::Relaxed)
    }

    /// Never blocks. If the disk has fallen 30 s behind, the recording is reported as failed
    /// rather than holding up the replay buffer.
    pub fn push(&self, packet: Packet) {
        self.input.push(packet);
    }

    /// A marker at this engine time in microseconds, which becomes a chapter.
    pub fn mark(&self, at_us: i64) {
        self.markers.lock().unwrap().push(at_us);
    }

    pub fn failure(&self) -> Option<String> {
        self.input.failed.lock().unwrap().clone()
    }

    /// The sink may still have a little audio to send after the last video frame.
    pub(crate) fn into_parts(self) -> (Input, Writer) {
        (self.input, self.writer)
    }

    pub fn finish(self) -> Finished {
        drop(self.input);
        self.writer.join()
    }
}

impl Input {
    pub fn push(&self, packet: Packet) {
        // Once a packet is dropped, later ones would leave a hole: frames referring to pictures
        // that aren't in the file, and a gap in the sound. The file ends where the queue does.
        if self.overflowed.load(Ordering::Relaxed) {
            return;
        }
        // Counted before sending, so the writer can never take it off first.
        self.backlog.queued();
        let sent = self.tx.try_send(packet);
        if sent.is_err() {
            self.backlog.done();
        }
        if let Err(TrySendError::Full(_)) = sent {
            if !self.overflowed.swap(true, Ordering::Relaxed) {
                self.backlog.overflowed();
                *self.failed.lock().unwrap() = Some("recording stopped, the disk is too slow to keep up".into());
            }
        }
    }
}

impl Writer {
    pub fn path(&self) -> &Path {
        self.alternate.get().unwrap_or(&self.requested)
    }

    pub fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }

    pub fn join(self) -> Finished {
        self.thread.join().unwrap_or_else(|_| Finished {
            path: self.alternate.get().cloned().unwrap_or(self.requested),
            bytes: self.bytes.load(Ordering::Relaxed),
            error: Some("recording thread panicked".into()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::{AudioFormat, Codec, VideoFormat};

    fn tracks() -> Tracks {
        Tracks {
            video: VideoFormat { codec: Codec::H264, width: 16, height: 16, fps: 60, config: vec![1, 0x64, 0, 0x1f, 0xff, 0xe0, 0] },
            audio: vec![AudioFormat { name: "a".into(), asc: vec![0x11, 0x90] }],
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tape-record-{}", std::process::id()));
        dir.join(name)
    }

    #[test]
    fn a_slow_stretch_counts_once_until_the_queue_drains() {
        let events = Arc::new(AtomicU64::new(0));
        let backlog = Backlog::new(4, 1, events.clone());
        let count = || events.load(Ordering::Relaxed);
        for _ in 0..3 {
            backlog.queued();
        }
        assert_eq!(count(), 0);
        backlog.queued();
        backlog.queued();
        assert_eq!(count(), 1);
        // Drains to 2: still behind, so passing the mark again isn't a new event.
        for _ in 0..3 {
            backlog.done();
        }
        backlog.queued();
        backlog.queued();
        assert_eq!(count(), 1);
        for _ in 0..4 {
            backlog.done();
        }
        for _ in 0..4 {
            backlog.queued();
        }
        assert_eq!(count(), 2);
        backlog.overflowed();
        assert_eq!(count(), 3);
    }

    #[test]
    fn simultaneous_writers_cannot_truncate_an_existing_recording_or_each_other() {
        let path = scratch("collision.mp4");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"original").unwrap();
        let a = Recorder::start(&path, &tracks()).unwrap();
        let b = Recorder::start(&path, &tracks()).unwrap();
        for recorder in [&a, &b] {
            recorder.push(Packet { track: 0, pts: 0, key: true, data: Arc::new(vec![1; 64]) });
        }
        let mut files = [a.finish(), b.finish()];
        files.sort_by(|a, b| a.path.cmp(&b.path));
        for (i, file) in files.iter().enumerate() {
            assert_eq!(file.path, crate::naming::numbered(&path, i as u32 + 2));
            assert!(file.error.is_none() && file.bytes > 0);
            assert_eq!(std::fs::metadata(&file.path).unwrap().len(), file.bytes);
            std::fs::remove_file(&file.path).unwrap();
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_recording_shorter_than_a_fragment_reports_its_size() {
        let path = scratch("short.mp4");
        let t = tracks();
        let recorder = Recorder::start(&path, &t).unwrap();
        // 1.5 s: less than one fragment, so nothing but the header is on disk until finish.
        for frame in 0..90 {
            recorder.push(Packet { track: 0, pts: frame, key: frame == 0, data: Arc::new(vec![7; 1000]) });
            if frame % 2 == 0 {
                let pts = frame * 800;
                recorder.push(Packet { track: 1, pts, key: true, data: Arc::new(vec![9; 100]) });
            }
        }
        let finished = recorder.finish();
        assert!(finished.error.is_none(), "{:?}", finished.error);
        let on_disk = std::fs::metadata(&path).unwrap().len();
        assert_eq!(finished.bytes, on_disk);
        assert!(on_disk > 90 * 1000);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_file_that_cant_be_opened_is_reported_without_blocking() {
        // A file where the folder should be, so neither it nor the recording can be created.
        let blocker = scratch("blocker");
        std::fs::create_dir_all(blocker.parent().unwrap()).unwrap();
        std::fs::write(&blocker, b"x").unwrap();
        let path = blocker.join("game.mp4");
        let recorder = Recorder::start(&path, &tracks()).unwrap();
        for _ in 0..500 {
            if recorder.failure().is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(recorder.failure().is_some_and(|m| m.contains("can't create")));
        // More than the queue holds: the thread has to go on taking packets off it.
        for n in 0..QUEUE as i64 * 2 {
            recorder.push(Packet { track: 0, pts: n, key: n == 0, data: Arc::new(vec![7]) });
            if n % 1024 == 0 {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        let finished = recorder.finish();
        assert_eq!((finished.path, finished.bytes), (path, 0));
        assert!(finished.error.is_some_and(|m| m.contains("can't create")));
        let _ = std::fs::remove_file(blocker);
    }

    #[test]
    fn nothing_is_written_after_an_overflow() {
        let path = scratch("overflowed.mp4");
        let recorder = Recorder::start(&path, &tracks()).unwrap();
        let frame = |n: i64| Packet { track: 0, pts: n, key: n == 0, data: Arc::new(vec![7; 1000]) };
        for n in 0..10 {
            recorder.push(frame(n));
        }
        // As `push` leaves it when the queue was full.
        recorder.input.overflowed.store(true, Ordering::Relaxed);
        for n in 10..90 {
            recorder.push(frame(n));
        }
        let finished = recorder.finish();
        assert!(finished.error.is_none(), "{:?}", finished.error);
        assert!(finished.bytes > 10 * 1000 && finished.bytes < 20 * 1000, "{} bytes", finished.bytes);
        let _ = std::fs::remove_file(path);
    }
}
