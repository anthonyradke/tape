//! The boundary between the platform-free engine and the code that touches hardware.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tape_core::game::Foreground;
use tape_core::ipc::{AudioSource, Monitor, Probe};
use tape_core::settings::Settings;
use tape_core::sink::Sink;

/// `Backend::open_audio`'s error for a chosen device that's no longer there.
pub const DEVICE_NOT_FOUND: &str = "Device not found";

/// The engine's timeline. It runs from process start and survives pipeline restarts, which is
/// what lets a recording carry on across one.
#[derive(Clone, Copy)]
pub struct Clock {
    start: Instant,
}

impl Clock {
    pub fn new() -> Self {
        Clock { start: Instant::now() }
    }

    pub fn now_us(&self) -> i64 {
        self.start.elapsed().as_micros() as i64
    }

    pub fn now_samples(&self) -> i64 {
        tape_core::packet::from_micros(self.now_us(), tape_core::packet::AUDIO_RATE)
    }
}

impl Default for Clock {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Default)]
pub struct VideoStats {
    /// Clock milliseconds at the video thread's last sign of life.
    pub beat_ms: AtomicU64,
    pub encoded: AtomicU64,
    pub dropped: AtomicU64,
    /// Frames that took longer than a frame's time from capture to bitstream.
    pub late: AtomicU64,
    pub encode_us: AtomicU32,
    pub bytes: AtomicU64,
    pub width: AtomicU32,
    pub height: AtomicU32,
    pub running: AtomicBool,
    pub method: Mutex<String>,
    pub problem: Mutex<Option<String>>,
    /// `problem` is Windows holding capture back for a while, see `VideoStatus::transient`.
    pub transient: AtomicBool,
}

impl VideoStats {
    pub fn beat(&self, clock: &Clock) {
        self.beat_ms.store(clock.now_us() as u64 / 1000, Ordering::Relaxed);
    }
}

#[derive(Clone)]
pub struct VideoContext {
    pub sink: Arc<Sink>,
    pub clock: Clock,
    pub stop: Arc<AtomicBool>,
    pub stats: Arc<VideoStats>,
    /// The bitrate to encode at, in Mbps, which can change while the pipeline runs: the encoder
    /// takes a new one without starting over, so the replay buffer carries on. 0 means the one in
    /// the settings the pipeline started with.
    pub bitrate_mbps: Arc<AtomicU32>,
    /// Capture `Settings::monitor` or nothing: set for the other monitors kept for replay, which
    /// mustn't fall back to the primary one while theirs is unplugged, as the main one does.
    pub exact_monitor: bool,
}

#[derive(Default)]
pub struct AudioShared {
    /// Percent, live: volume changes need no restart.
    pub system_volume: AtomicU32,
    pub mic_volume: AtomicU32,
    /// Milliseconds, live like the volumes.
    pub mic_delay_ms: AtomicU32,
    pub system: Mutex<Option<AudioSource>>,
    pub mic: Mutex<Option<AudioSource>>,
    /// Audio glitches so far, for the quality counters. See `QualityCounts`.
    pub system_glitches: AtomicU64,
    pub mic_glitches: AtomicU64,
}

/// Where audio goes: the main monitor's sink and those of the other monitors kept for replay,
/// which all get the same sound. The list changes while the audio thread runs, so keeping
/// another monitor doesn't reopen any device.
#[derive(Default)]
pub struct Sinks(Mutex<Vec<Arc<Sink>>>);

impl Sinks {
    pub fn new(sinks: Vec<Arc<Sink>>) -> Arc<Sinks> {
        Arc::new(Sinks(Mutex::new(sinks)))
    }

    pub fn set(&self, sinks: Vec<Arc<Sink>>) {
        *self.0.lock().unwrap() = sinks;
    }

    pub fn audio(&self, track: usize, pts: i64, data: Vec<u8>) {
        let sinks = self.0.lock().unwrap().clone();
        if let Some((last, others)) = sinks.split_last() {
            for sink in others {
                sink.audio(track, pts, data.clone());
            }
            last.audio(track, pts, data);
        }
    }
}

#[derive(Clone)]
pub struct AudioContext {
    pub sinks: Arc<Sinks>,
    pub clock: Clock,
    pub stop: Arc<AtomicBool>,
    pub shared: Arc<AudioShared>,
}

/// Stereo float samples, placed on the timeline.
pub struct AudioBlock {
    pub at: i64,
    pub stereo: Vec<f32>,
    /// The device says audio was lost just before this block.
    pub discontinuity: bool,
}

pub trait AudioInput {
    fn name(&self) -> String;
    /// Name and format, for the log.
    fn describe(&self) -> String {
        self.name()
    }
    /// Everything available now, without blocking. An error means reopen the device.
    fn read(&mut self, out: &mut Vec<AudioBlock>) -> Result<(), String>;
    /// True when this input follows the Windows default and the default has moved.
    fn is_stale(&self) -> bool {
        false
    }
    /// Game audio with tape's own sounds left out, from `Backend::open_excluding`.
    fn excludes_tape(&self) -> bool {
        false
    }
}

pub trait AacEncoder {
    /// One AAC_FRAME of 16-bit stereo. Returns finished frames, which may be none while the
    /// encoder fills its delay line.
    fn encode(&mut self, pcm: &[u8]) -> Result<Vec<Vec<u8>>, String>;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    System,
    Mic,
}

pub trait Backend: Send + Sync + 'static {
    fn probe(&self) -> Probe;
    /// The monitors as `probe` lists them, without asking the GPU anything else.
    fn monitors(&self) -> Vec<Monitor> {
        self.probe().monitors
    }
    /// Blocks until `ctx.stop` is set or the pipeline fails.
    fn run_video(&self, settings: &Settings, ctx: &VideoContext) -> Result<(), String>;
    fn open_audio(&self, source: Source, device: &str, clock: Clock) -> Result<Box<dyn AudioInput>, String>;
    /// Game audio from the default output with what `pid` and the processes it started play left
    /// out. An error where that can't be done, and device loopback is used instead.
    fn open_excluding(&self, _pid: u32, _clock: Clock) -> Result<Box<dyn AudioInput>, String> {
        Err("not supported here".into())
    }
    fn aac_encoder(&self) -> Result<Box<dyn AacEncoder>, String>;
    /// Called on each audio thread before it opens anything.
    fn audio_thread_setup(&self) {}
    fn foreground(&self) -> Option<Foreground>;
    fn default_folder(&self) -> std::path::PathBuf;
    fn self_test(&self, settings: &Settings) -> String;
}
