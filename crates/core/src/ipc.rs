//! The host talks to the engine process with one JSON object per line over stdin and stdout.

use serde::{Deserialize, Serialize};

use crate::packet::Codec;
use crate::settings::Settings;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "camelCase")]
pub enum Command {
    Configure { settings: Box<Settings> },
    /// `seconds` asks for at most that much, for the short clip key; None is the replay length.
    /// `request` is passed back in the `Saved` or `Error` it ends in, for the host to tell its own
    /// saves apart (the one it shares once saved). 0 when that doesn't matter.
    ///
    /// `monitors` are the output ids to take a clip from, each kept for replay; empty is the main
    /// monitor alone. A clip comes from each, and exactly one `Saved` or clip `Error` answers the
    /// request; the other monitors' files come as `Saved` with `extra` set.
    SaveClip {
        #[serde(default)]
        seconds: Option<u32>,
        #[serde(default)]
        request: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        monitors: Vec<String>,
    },
    StartRecording,
    StopRecording,
    SetReplay { on: bool },
    /// A marker at this point of the recording, which the file gets as a chapter.
    AddMarker,
    Probe,
    Shutdown,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct VideoStatus {
    pub running: bool,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub method: String,
    /// Time from capture to finished bitstream for the last frame.
    pub encode_ms: f32,
    pub dropped: u64,
    pub bitrate_kbps: u32,
    /// Last problem, cleared once frames flow again.
    pub problem: Option<String>,
    /// The problem is Windows holding capture back for a while (the lock screen, a UAC prompt,
    /// the monitor turned off), which ends by itself and isn't worth an alarm.
    pub transient: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AudioSource {
    pub name: String,
    pub running: bool,
    pub peak: f32,
    pub problem: Option<String>,
    /// Game audio with tape's own sounds left out.
    pub excludes_tape: bool,
}

/// One monitor whose replay is kept, for picking which to save from.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MonitorReplay {
    /// Output id, as in `Monitor::id`.
    pub id: String,
    /// "Monitor 2", as the probe names it.
    pub name: String,
    /// The monitor in `Settings::monitor`, which is also recorded.
    pub main: bool,
    pub running: bool,
    pub problem: Option<String>,
    pub replay_seconds: f32,
    /// How long a clip saved from it now would be.
    pub clip_seconds: f32,
    /// Totals since the engine started, for the performance test: frames encoded, frames capture
    /// couldn't deliver in time, and frames that took longer than a frame's time.
    pub frames: u64,
    pub dropped: u64,
    pub late: u64,
}

/// Things that went wrong without stopping anything, which show in clips as stutter or crackle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct QualityCounts {
    /// Frames capture couldn't deliver by their time, which the video skips.
    pub dropped_frames: u64,
    /// Frames that took longer than a frame's time to capture, convert and encode.
    pub late_frames: u64,
    /// Overlaps cut, lost packets, and for the mic gaps filled with silence: game audio, then mic.
    pub system_glitches: u64,
    pub mic_glitches: u64,
    /// Times the recording's writer fell far behind, or the disk couldn't keep up at all.
    pub slow_disk: u64,
}

impl QualityCounts {
    /// What happened between `earlier` and these.
    pub fn since(&self, earlier: &QualityCounts) -> QualityCounts {
        QualityCounts {
            dropped_frames: self.dropped_frames.saturating_sub(earlier.dropped_frames),
            late_frames: self.late_frames.saturating_sub(earlier.late_frames),
            system_glitches: self.system_glitches.saturating_sub(earlier.system_glitches),
            mic_glitches: self.mic_glitches.saturating_sub(earlier.mic_glitches),
            slow_disk: self.slow_disk.saturating_sub(earlier.slow_disk),
        }
    }

    pub fn is_clean(&self) -> bool {
        *self == QualityCounts::default()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Quality {
    /// Since replay or recording started.
    pub total: QualityCounts,
    pub seconds: f32,
    /// The last `recent_seconds`, at most a few minutes.
    pub recent: QualityCounts,
    pub recent_seconds: f32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Status {
    pub video: VideoStatus,
    pub system: Option<AudioSource>,
    pub mic: Option<AudioSource>,
    pub replay_on: bool,
    pub replay_seconds: f32,
    /// How long a clip saved now would be: shorter than the buffer right after another clip.
    pub clip_seconds: f32,
    pub replay_target: u32,
    pub replay_bytes: u64,
    pub recording: bool,
    pub recording_seconds: f32,
    pub recording_bytes: u64,
    pub recording_path: Option<String>,
    /// Recordings that have stopped (or split) and are still being finished on disk.
    pub finishing: Vec<String>,
    /// Times the video pipeline has been restarted since the engine started.
    pub restarts: u32,
    /// Where a clip saved now would go.
    pub game: String,
    pub quality: Quality,
    /// Every monitor whose replay is kept, the main one first. Only that one while replay is off.
    pub monitors: Vec<MonitorReplay>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Monitor {
    pub id: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub hz: u32,
    pub primary: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
}

/// The largest frame the GPU's encoder takes for one codec. The output size is scaled down to fit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodecLimit {
    pub codec: Codec,
    pub max_width: u32,
    pub max_height: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Probe {
    pub gpu: String,
    pub driver: String,
    pub codecs: Vec<Codec>,
    /// One entry per codec in `codecs`, when the driver answered.
    pub limits: Vec<CodecLimit>,
    pub nvenc_error: Option<String>,
    pub monitors: Vec<Monitor>,
    pub outputs: Vec<AudioDevice>,
    pub inputs: Vec<AudioDevice>,
    /// Physical RAM, 0 if unknown.
    pub ram_bytes: u64,
    /// The most the replay buffer may hold, whatever its length and bitrate, 0 if unlimited.
    pub replay_limit_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SavedKind {
    Clip,
    Recording,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "evt", rename_all = "camelCase")]
pub enum Event {
    Status { status: Box<Status> },
    Probe { probe: Box<Probe> },
    Saved {
        kind: SavedKind,
        path: String,
        bytes: u64,
        /// The `SaveClip` request this answers, 0 for none.
        #[serde(default)]
        request: u64,
        /// A recording's earlier part, split off by a parameter change while recording goes on.
        #[serde(default)]
        part: bool,
        /// Another monitor's clip from a save that saved from several. The request's answer is a
        /// separate event, so this one gets no sound of its own.
        #[serde(default)]
        extra: bool,
    },
    /// The answer to `AddMarker`: how far into the recording's file it went, or None when no
    /// recording is being written.
    Marked { seconds: Option<f64> },
    /// `clip` is set when this is the answer to a save request, so the host can play the failure cue.
    /// `stopped` is set when the recording has ended. An error in a file that was split off while
    /// the recording goes on in the next one leaves it unset.
    Error {
        message: String,
        clip: bool,
        #[serde(default)]
        stopped: bool,
        /// The `SaveClip` request this answers, 0 for none.
        #[serde(default)]
        request: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_from_an_older_engine_still_parse() {
        let event: Event = serde_json::from_str(r#"{"evt":"error","message":"x","clip":false}"#).unwrap();
        assert!(matches!(event, Event::Error { stopped: false, .. }));
        let status: Status = serde_json::from_str(r#"{"video":{"running":true,"problem":"x"}}"#).unwrap();
        assert!(!status.video.transient);
    }

    #[test]
    fn a_save_without_a_length_is_a_full_one() {
        let command: Command = serde_json::from_str(r#"{"cmd":"saveClip"}"#).unwrap();
        assert!(matches!(command, Command::SaveClip { seconds: None, request: 0, ref monitors } if monitors.is_empty()));
        let command: Command = serde_json::from_str(r#"{"cmd":"saveClip","seconds":30,"request":4,"monitors":["a","b"]}"#).unwrap();
        assert!(matches!(command, Command::SaveClip { seconds: Some(30), request: 4, ref monitors } if monitors.len() == 2));
        let event: Event = serde_json::from_str(r#"{"evt":"saved","kind":"clip","path":"a","bytes":1}"#).unwrap();
        assert!(matches!(event, Event::Saved { request: 0, extra: false, .. }));
    }

    #[test]
    fn new_fields_are_sent() {
        let line = serde_json::to_string(&Event::Error { message: "x".into(), clip: false, stopped: true, request: 0 }).unwrap();
        assert!(line.contains(r#""stopped":true"#), "{line}");
        let video = VideoStatus { transient: true, ..Default::default() };
        assert!(serde_json::to_string(&video).unwrap().contains(r#""transient":true"#));
    }
}
