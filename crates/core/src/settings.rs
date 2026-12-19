use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::packet::Codec;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Preset {
    Fast,
    Balanced,
    Quality,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaptureMethod {
    /// Desktop Duplication, falling back to Windows Graphics Capture.
    Auto,
    Duplication,
    Graphics,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Hotkeys {
    pub save_clip: String,
    pub toggle_recording: String,
    pub toggle_replay: String,
    pub overlay: String,
    /// Saves only the last `Settings::short_clip_seconds`.
    pub short_clip: String,
    /// Saves a clip and copies a link to it, when sharing is set up.
    pub share_clip: String,
    /// Marks a moment in a recording.
    pub marker: String,
    /// Saves a clip from every monitor kept for instant replay at once.
    pub save_all_monitors: String,
    /// Keys that save a clip from one monitor, by output id. Only monitors kept for replay count.
    pub save_monitor: BTreeMap<String, String>,
}

impl Default for Hotkeys {
    /// The same keys ShadowPlay uses, so muscle memory carries over.
    fn default() -> Self {
        Hotkeys {
            save_clip: "Alt+F10".into(),
            toggle_recording: "Alt+F9".into(),
            toggle_replay: "Alt+Shift+F10".into(),
            overlay: "Alt+Z".into(),
            // Beside the save key. Neither Windows nor the NVIDIA app uses it.
            short_clip: "Alt+F11".into(),
            // None: it only works once a share server is set up, so it holds no key until then.
            share_clip: String::new(),
            // Next to record. ShadowPlay had it for broadcasting, which the NVIDIA app dropped.
            marker: "Alt+F8".into(),
            // Only of use with more than one monitor kept, so unbound.
            save_all_monitors: String::new(),
            save_monitor: BTreeMap::new(),
        }
    }
}

/// What one game changes from the global settings while it's the game in front. Unset fields
/// keep the global value.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GameSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay_seconds: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate_mbps: Option<u32>,
}

pub const FOLLOW_DEFAULT: &str = "default";
pub const NO_DEVICE: &str = "";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    /// Empty means Videos\Tape. Clips go in a folder per game under it.
    pub folder: String,
    /// Output device name, empty for the primary monitor. It's the one recorded, and where the
    /// overlay opens.
    pub monitor: String,
    /// Other monitors (output ids) whose last `replay_seconds` are kept as well, each with a
    /// capture and encoder of its own, so a clip can be saved from any of them.
    pub replay_monitors: Vec<String>,
    /// The monitors Save clip and Save short clip take a clip from, by output id. Ones not kept
    /// (any more) are passed over; none left means the main one. See `save_from`.
    pub save_monitors: Vec<String>,
    /// Output size in pixels along the short edge, as in 1440p, 0 for the monitor's own resolution.
    /// Can be above the monitor's, which upscales.
    pub resolution: u32,
    pub fps: u32,
    pub codec: Codec,
    pub bitrate_mbps: u32,
    pub preset: Preset,
    pub capture: CaptureMethod,
    pub show_cursor: bool,
    pub replay: bool,
    pub replay_seconds: u32,
    /// Length of a clip from the short clip key, cut to the replay length if that's shorter.
    pub short_clip_seconds: u32,
    /// Output device to record: "default" follows Windows, "" records none, otherwise an id.
    pub system_audio: String,
    /// Leave tape's own sounds (its cues and clips played in it) out of game audio. Windows can
    /// only do that for the default output device, so a chosen device ignores this.
    pub exclude_tape_audio: bool,
    /// Input device, same convention.
    pub microphone: String,
    pub system_volume: u32,
    pub mic_volume: u32,
    /// How far the mic is moved earlier, for headsets and mic software that deliver it late.
    pub mic_delay_ms: u32,
    /// Keep game audio and mic as separate tracks instead of mixing them.
    pub separate_tracks: bool,
    pub hotkeys: Hotkeys,
    pub sounds: bool,
    /// Address of the share server behind "Copy link", empty until set up. See share/README.md.
    pub share_server: String,
    /// Its upload key, which lets this app upload and delete links.
    pub share_key: String,
    /// Replay length and bitrate by game name (the clip folder's name), used while that game is
    /// the last one seen in front. See `for_game`.
    pub per_game: BTreeMap<String, GameSettings>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            folder: String::new(),
            monitor: String::new(),
            replay_monitors: Vec::new(),
            save_monitors: Vec::new(),
            resolution: 0,
            fps: 60,
            codec: Codec::H264,
            bitrate_mbps: 50,
            preset: Preset::Balanced,
            capture: CaptureMethod::Auto,
            show_cursor: true,
            replay: true,
            replay_seconds: 120,
            short_clip_seconds: 30,
            system_audio: FOLLOW_DEFAULT.into(),
            exclude_tape_audio: true,
            microphone: NO_DEVICE.into(),
            system_volume: 100,
            mic_volume: 100,
            mic_delay_ms: 0,
            separate_tracks: false,
            hotkeys: Hotkeys::default(),
            sounds: true,
            share_server: String::new(),
            share_key: String::new(),
            per_game: BTreeMap::new(),
        }
    }
}

pub const AUDIO_KBPS: u32 = 192;
/// Most other monitors kept for replay. Each is a capture and an encoder session more; GeForce
/// drivers allow eight sessions, and sharing a clip uses one too.
pub const MAX_REPLAY_MONITORS: usize = 4;
/// The mixer waits this much longer for the mic at most, so it's kept short.
pub const MAX_MIC_DELAY_MS: u32 = 300;
/// Peak bitrate as a multiple of the target; the encoder runs VBR.
const PEAK: f64 = 1.5;

impl Settings {
    /// Reads a settings file field by field: anything that doesn't fit (a wrong type, a value
    /// from a newer version) falls back to its default and the rest is kept, so one bad value
    /// can't wipe the hotkeys, folder and share key. The flag says whether anything was dropped.
    pub fn from_json_lenient(text: &str) -> (Settings, bool) {
        // Notepad and PowerShell can save a byte order mark, which isn't JSON.
        let text = text.trim_start_matches('\u{feff}');
        let Ok(serde_json::Value::Object(mut file)) = serde_json::from_str::<serde_json::Value>(text) else {
            return (Settings::default(), true);
        };
        let Ok(serde_json::Value::Object(mut accepted)) = serde_json::to_value(Settings::default()) else {
            return (Settings::default(), true);
        };
        let mut dropped = false;
        // Maps, not structs: `merge` would leave out every game and monitor it doesn't already have.
        let games = file.remove("perGame");
        let monitor_keys = match file.get_mut("hotkeys") {
            Some(serde_json::Value::Object(hotkeys)) => hotkeys.remove("saveMonitor"),
            _ => None,
        };
        merge(&mut accepted, &file, &mut dropped, &|candidate| {
            serde_json::from_value::<Settings>(serde_json::Value::Object(candidate.clone())).is_ok()
        });
        let mut settings: Settings = serde_json::from_value(serde_json::Value::Object(accepted)).unwrap_or_default();
        match games {
            None => {}
            Some(serde_json::Value::Object(games)) => {
                for (name, value) in games {
                    let game = serde_json::from_value::<GameSettings>(value.clone()).unwrap_or_else(|_| {
                        dropped = true;
                        let field = |key: &str| value.get(key).and_then(|v| v.as_u64()).and_then(|v| u32::try_from(v).ok());
                        GameSettings { replay_seconds: field("replaySeconds"), bitrate_mbps: field("bitrateMbps") }
                    });
                    settings.per_game.insert(name, game);
                }
            }
            Some(_) => dropped = true,
        }
        match monitor_keys {
            None => {}
            Some(serde_json::Value::Object(keys)) => {
                for (id, key) in keys {
                    match key {
                        serde_json::Value::String(key) => {
                            settings.hotkeys.save_monitor.insert(id, key);
                        }
                        _ => dropped = true,
                    }
                }
            }
            Some(_) => dropped = true,
        }
        (settings, dropped)
    }

    /// Forces every value into a range the engine can run, so a hand-edited or old settings file
    /// can never stop it starting.
    pub fn normalized(mut self) -> Self {
        self.fps = self.fps.clamp(15, 360);
        self.bitrate_mbps = self.bitrate_mbps.clamp(1, 500);
        self.replay_seconds = self.replay_seconds.clamp(5, 3600);
        self.short_clip_seconds = self.short_clip_seconds.clamp(5, 3600);
        self.system_volume = self.system_volume.min(200);
        self.mic_volume = self.mic_volume.min(200);
        self.mic_delay_ms = self.mic_delay_ms.min(MAX_MIC_DELAY_MS);
        if self.resolution != 0 {
            self.resolution = self.resolution.clamp(144, 4320);
        }
        self.per_game = std::mem::take(&mut self.per_game)
            .into_iter()
            .map(|(name, game)| {
                let game = GameSettings {
                    replay_seconds: game.replay_seconds.map(|s| s.clamp(5, 3600)),
                    bitrate_mbps: game.bitrate_mbps.map(|b| b.clamp(1, 500)),
                };
                (name.trim().to_string(), game)
            })
            .filter(|(name, _)| !name.is_empty())
            .collect();
        self.replay_monitors = distinct(std::mem::take(&mut self.replay_monitors));
        self.replay_monitors.truncate(MAX_REPLAY_MONITORS);
        self.save_monitors = distinct(std::mem::take(&mut self.save_monitors));
        self.hotkeys.save_monitor.retain(|id, key| !id.trim().is_empty() && !key.trim().is_empty());
        self.share_server = self.share_server.trim().trim_end_matches('/').to_string();
        self.share_key = self.share_key.trim().to_string();
        self
    }

    /// Every monitor whose replay is kept, by output id: `main` (the main monitor's id as the
    /// probe has it) first, then the others.
    pub fn kept_monitors(&self, main: &str) -> Vec<String> {
        let mut kept = vec![main.to_string()];
        kept.extend(self.replay_monitors.iter().filter(|id| *id != main).cloned());
        kept
    }

    /// The monitors a save takes clips from: `save_monitors` less any not kept, or the main one
    /// when that leaves none.
    pub fn save_from(&self, main: &str) -> Vec<String> {
        let kept = self.kept_monitors(main);
        let chosen: Vec<String> = self.save_monitors.iter().filter(|id| kept.contains(id)).cloned().collect();
        if chosen.is_empty() {
            vec![main.to_string()]
        } else {
            chosen
        }
    }

    /// Worst-case RAM for every monitor's replay buffer together.
    pub fn replay_ram_total(&self, main: &str) -> u64 {
        self.replay_ram_bytes() * self.kept_monitors(main).len() as u64
    }

    /// Worst-case RAM for one monitor's replay buffer, for showing next to the length setting.
    pub fn replay_ram_bytes(&self) -> u64 {
        let tracks = if self.separate_tracks { 2 } else { 1 };
        let audio = (AUDIO_KBPS * tracks) as f64 * 1000.0;
        let video = self.bitrate_mbps as f64 * 1e6 * PEAK;
        // The ring keeps a few seconds past the replay length to reach a keyframe.
        ((video + audio) / 8.0 * (self.replay_seconds + 3) as f64) as u64
    }

    pub fn peak_kbps(&self) -> u32 {
        (self.bitrate_mbps as f64 * 1000.0 * PEAK) as u32
    }

    /// Output size for a monitor, up or down, keeping its shape, with even dimensions as the encoder
    /// needs. Goes by the short edge, so 1440p means the same on a monitor turned on its side.
    /// `max` is the largest the encoder takes (H.264 on NVENC stops at 4096 wide, which a 21:9
    /// monitor at 2160p passes); a size over it is scaled down to fit, still keeping the shape.
    pub fn output_size(&self, width: u32, height: u32, max: (u32, u32)) -> (u32, u32) {
        let short = width.min(height).max(1) as u64;
        let scale = |edge: u32| edge as u64 * self.resolution as u64 / short;
        let (mut w, mut h) = if self.resolution == 0 { (width as u64, height as u64) } else { (scale(width), scale(height)) };
        let (max_w, max_h) = (max.0.max(2) as u64, max.1.max(2) as u64);
        if w > max_w || h > max_h {
            // Whichever edge is further over decides the factor.
            if w * max_h >= h * max_w {
                (w, h) = (max_w, h * max_w / w.max(1));
            } else {
                (w, h) = (w * max_h / h.max(1), max_h);
            }
        }
        (w as u32 & !1, h as u32 & !1)
    }

    /// These settings with `game`'s replay length and bitrate in place of the global ones, if it
    /// has any. Names match whatever their case, as folder names do on Windows.
    pub fn for_game(&self, game: Option<&str>) -> Settings {
        let mut out = self.clone();
        let found = game.and_then(|g| self.per_game.iter().find(|(name, _)| name.eq_ignore_ascii_case(g)));
        if let Some((_, game)) = found {
            out.replay_seconds = game.replay_seconds.unwrap_or(out.replay_seconds);
            out.bitrate_mbps = game.bitrate_mbps.unwrap_or(out.bitrate_mbps);
        }
        out
    }

    /// Whether changing from `other` means restarting the encoder.
    pub fn video_differs(&self, other: &Settings) -> bool {
        self.bitrate_mbps != other.bitrate_mbps || self.restarts_video(other)
    }

    /// Whether changing from `other` needs a new encoder session. The bitrate alone doesn't: the
    /// running session takes a new one.
    pub fn restarts_video(&self, other: &Settings) -> bool {
        self.monitor != other.monitor
            || self.resolution != other.resolution
            || self.fps != other.fps
            || self.codec != other.codec
            || self.preset != other.preset
            || self.capture != other.capture
            || self.show_cursor != other.show_cursor
    }

    /// Whether changing from `other` means reopening audio devices.
    pub fn audio_differs(&self, other: &Settings) -> bool {
        self.system_audio != other.system_audio
            || self.exclude_tape_audio != other.exclude_tape_audio
            || self.microphone != other.microphone
            || self.separate_tracks != other.separate_tracks
    }
}

/// Trimmed, without blanks or repeats, in the order given.
fn distinct(ids: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        let id = id.trim().to_string();
        if !id.is_empty() && !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

type Map = serde_json::Map<String, serde_json::Value>;

/// Copies each field of `file` that `fits` into `into`, field by field. Unknown keys are left
/// out as serde would; nested objects (the hotkeys) are merged the same way, one key at a time.
fn merge(into: &mut Map, file: &Map, dropped: &mut bool, fits: &dyn Fn(&Map) -> bool) {
    for (key, value) in file {
        let Some(old) = into.get(key).cloned() else { continue };
        into.insert(key.clone(), value.clone());
        if fits(into) {
            continue;
        }
        into.insert(key.clone(), old.clone());
        match (old, value) {
            (serde_json::Value::Object(mut inner), serde_json::Value::Object(given)) => {
                let fits_inner = |candidate: &Map| {
                    let mut whole = into.clone();
                    whole.insert(key.clone(), serde_json::Value::Object(candidate.clone()));
                    fits(&whole)
                };
                merge(&mut inner, given, dropped, &fits_inner);
                into.insert(key.clone(), serde_json::Value::Object(inner));
            }
            _ => *dropped = true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_settings_files_fill_in_defaults() {
        let s: Settings = serde_json::from_str(r#"{"fps": 144, "somethingOld": 1}"#).unwrap();
        assert_eq!(s.fps, 144);
        assert_eq!(s.bitrate_mbps, 50);
        assert_eq!(s.hotkeys.save_clip, "Alt+F10");
    }

    #[test]
    fn settings_saved_before_the_overlay_existed_get_its_key() {
        let s: Settings = serde_json::from_str(r#"{"hotkeys": {"saveClip": "F8"}}"#).unwrap();
        assert_eq!((s.hotkeys.save_clip.as_str(), s.hotkeys.overlay.as_str()), ("F8", "Alt+Z"));
    }

    fn lenient(text: &str) -> (Settings, bool) {
        Settings::from_json_lenient(text)
    }

    const KEPT: &str = r#""folder": "D:\\Clips", "shareKey": "k", "hotkeys": {"saveClip": "F8"}"#;

    fn assert_kept(s: &Settings) {
        assert_eq!((s.folder.as_str(), s.share_key.as_str(), s.hotkeys.save_clip.as_str()), ("D:\\Clips", "k", "F8"));
    }

    #[test]
    fn a_float_where_a_whole_number_goes_keeps_everything_else() {
        let (s, dropped) = lenient(&format!(r#"{{{KEPT}, "systemVolume": 100.0, "fps": 144}}"#));
        assert!(dropped);
        assert_kept(&s);
        assert_eq!((s.system_volume, s.fps), (100, 144));
    }

    #[test]
    fn a_null_string_keeps_everything_else() {
        let (s, dropped) = lenient(&format!(r#"{{{KEPT}, "monitor": null}}"#));
        assert!(dropped);
        assert_kept(&s);
        assert_eq!(s.monitor, "");
    }

    #[test]
    fn a_negative_volume_keeps_everything_else() {
        let (s, dropped) = lenient(&format!(r#"{{{KEPT}, "micVolume": -1}}"#));
        assert!(dropped);
        assert_kept(&s);
        assert_eq!(s.mic_volume, 100);
    }

    #[test]
    fn an_unknown_preset_from_a_newer_version_keeps_everything_else() {
        let (s, dropped) = lenient(&format!(r#"{{{KEPT}, "preset": "lossless", "codec": "hevc"}}"#));
        assert!(dropped);
        assert_kept(&s);
        assert_eq!((s.preset, s.codec), (Preset::Balanced, Codec::Hevc));
    }

    #[test]
    fn one_bad_hotkey_keeps_the_others() {
        let (s, dropped) = lenient(r#"{"hotkeys": {"saveClip": "F8", "overlay": 5}}"#);
        assert!(dropped);
        assert_eq!((s.hotkeys.save_clip.as_str(), s.hotkeys.overlay.as_str()), ("F8", "Alt+Z"));
    }

    #[test]
    fn a_good_file_drops_nothing() {
        let text = serde_json::to_string(&Settings { fps: 144, folder: "x".into(), ..Default::default() }).unwrap();
        let (s, dropped) = lenient(&text);
        assert!(!dropped);
        assert_eq!(s, Settings { fps: 144, folder: "x".into(), ..Default::default() });
        // Unknown keys are what older and newer versions leave, not damage.
        assert!(!lenient(r#"{"somethingOld": 1}"#).1);
    }

    #[test]
    fn a_file_that_isnt_json_is_reported() {
        assert_eq!(lenient("{\"fps\": 14"), (Settings::default(), true));
        assert_eq!(lenient("[]"), (Settings::default(), true));
    }

    #[test]
    fn nonsense_values_are_clamped() {
        let s = Settings { fps: 0, bitrate_mbps: 99_999, replay_seconds: 0, resolution: 3, ..Default::default() };
        let s = s.normalized();
        assert_eq!((s.fps, s.bitrate_mbps, s.replay_seconds, s.resolution), (15, 500, 5, 144));
    }

    const NO_LIMIT: (u32, u32) = (u32::MAX, u32::MAX);

    #[test]
    fn output_keeps_aspect_and_stays_even() {
        let s = Settings { resolution: 1080, ..Default::default() };
        assert_eq!(s.output_size(2560, 1440, NO_LIMIT), (1920, 1080));
        assert_eq!(s.output_size(3440, 1440, NO_LIMIT), (2580, 1080));
        let native = Settings::default();
        assert_eq!(native.output_size(1367, 769, NO_LIMIT), (1366, 768));
    }

    #[test]
    fn output_can_be_larger_than_the_monitor() {
        let at = |resolution| Settings { resolution, ..Default::default() }.output_size(1920, 1080, NO_LIMIT);
        assert_eq!(at(1440), (2560, 1440));
        assert_eq!(at(2160), (3840, 2160));
    }

    #[test]
    fn resolution_goes_by_the_short_edge() {
        let s = Settings { resolution: 1440, ..Default::default() };
        assert_eq!(s.output_size(1080, 1920, NO_LIMIT), (1440, 2560));
    }

    #[test]
    fn output_fits_the_encoder_limits() {
        let h264 = (4096, 4096);
        let s = Settings { resolution: 2160, ..Default::default() };
        // 5160x2160 is what 2160p asks of a 21:9 monitor.
        assert_eq!(s.output_size(3440, 1440, h264), (4096, 1714));
        assert_eq!(s.output_size(1440, 3440, h264), (1714, 4096));
        assert_eq!(s.output_size(3440, 1440, (8192, 8192)), (5160, 2160));
        // Native size of a super-wide monitor, and a limit tighter in height than width.
        assert_eq!(Settings::default().output_size(7680, 2160, h264), (4096, 1152));
        assert_eq!(Settings::default().output_size(3840, 2160, (4096, 2048)), (3640, 2048));
        // Within the limits nothing changes, and the result is always even.
        assert_eq!(s.output_size(1920, 1080, h264), (3840, 2160));
        let (w, h) = Settings::default().output_size(5001, 3001, (4095, 4095));
        assert!(w <= 4095 && h <= 4095 && w % 2 == 0 && h % 2 == 0, "{w}x{h}");
    }

    #[test]
    fn ram_estimate_matches_the_bitrate() {
        let s = Settings { bitrate_mbps: 50, replay_seconds: 120, ..Default::default() };
        let gb = s.replay_ram_bytes() as f64 / 1e9;
        assert!((1.1..1.2).contains(&gb), "{gb}");
    }

    #[test]
    fn a_game_overrides_only_what_it_sets() {
        let mut s = Settings::default();
        s.per_game.insert("Fortnite".into(), GameSettings { replay_seconds: Some(300), bitrate_mbps: None });
        s.per_game.insert("Counter-Strike 2".into(), GameSettings { replay_seconds: None, bitrate_mbps: Some(80) });
        let fortnite = s.for_game(Some("fortnite"));
        assert_eq!((fortnite.replay_seconds, fortnite.bitrate_mbps), (300, 50));
        let cs = s.for_game(Some("Counter-Strike 2"));
        assert_eq!((cs.replay_seconds, cs.bitrate_mbps), (120, 80));
        assert_eq!(s.for_game(Some("Minecraft")), s);
        assert_eq!(s.for_game(None), s);
    }

    #[test]
    fn per_game_settings_load_one_game_at_a_time() {
        let text = r#"{"fps": 144, "perGame": {"Fortnite": {"replaySeconds": 300}, "CS2": {"bitrateMbps": 80, "replaySeconds": "long"}, "Odd": 5}}"#;
        let (s, dropped) = lenient(text);
        assert!(dropped);
        assert_eq!(s.fps, 144);
        assert_eq!(s.per_game["Fortnite"], GameSettings { replay_seconds: Some(300), bitrate_mbps: None });
        assert_eq!(s.per_game["CS2"], GameSettings { replay_seconds: None, bitrate_mbps: Some(80) });
        assert_eq!(s.per_game["Odd"], GameSettings::default());
        let (s, dropped) = lenient(r#"{"perGame": {"Fortnite": {"bitrateMbps": 9999}, " ": {}}}"#);
        assert!(!dropped);
        let s = s.normalized();
        assert_eq!(s.per_game.len(), 1);
        assert_eq!(s.per_game["Fortnite"].bitrate_mbps, Some(500));
        // Unset fields stay out of the file.
        assert_eq!(serde_json::to_string(&s.per_game).unwrap(), r#"{"Fortnite":{"bitrateMbps":500}}"#);
        assert!(lenient(r#"{"perGame": []}"#).1);
    }

    #[test]
    fn only_encoder_settings_restart_the_encoder() {
        let a = Settings::default();
        assert!(!a.video_differs(&Settings { replay_seconds: 30, sounds: false, ..a.clone() }));
        assert!(a.video_differs(&Settings { bitrate_mbps: 10, ..a.clone() }));
        assert!(!a.restarts_video(&Settings { bitrate_mbps: 10, ..a.clone() }));
        assert!(a.restarts_video(&Settings { fps: 30, ..a.clone() }));
        assert!(a.audio_differs(&Settings { microphone: "x".into(), ..a.clone() }));
        assert!(a.audio_differs(&Settings { exclude_tape_audio: false, ..a.clone() }));
        assert!(!a.audio_differs(&Settings { mic_volume: 50, mic_delay_ms: 80, ..a.clone() }));
    }

    #[test]
    fn saves_take_only_kept_monitors_and_fall_back_to_the_main_one() {
        let s = Settings {
            replay_monitors: vec![" B ".into(), "A".into(), "B".into(), "".into()],
            save_monitors: vec!["C".into(), "B".into()],
            ..Default::default()
        }
        .normalized();
        assert_eq!(s.replay_monitors, ["B", "A"]);
        // The main one is never kept twice, whichever list names it.
        assert_eq!(s.kept_monitors("A"), ["A", "B"]);
        assert_eq!(s.save_from("A"), ["B"]);
        let none = Settings { save_monitors: vec!["C".into()], ..s.clone() };
        assert_eq!(none.save_from("A"), ["A"]);
        assert_eq!(s.replay_ram_total("A"), s.replay_ram_bytes() * 2);
        assert!(!s.restarts_video(&Settings { replay_monitors: vec![], save_monitors: vec![], ..s.clone() }));
    }

    #[test]
    fn monitor_keys_load_and_drop_blanks() {
        let (s, dropped) = lenient(r#"{"hotkeys": {"saveClip": "F8", "saveMonitor": {"\\\\.\\DISPLAY2": "Alt+F2", "x": ""}}}"#);
        assert!(!dropped);
        let s = s.normalized();
        assert_eq!(s.hotkeys.save_clip, "F8");
        assert_eq!(s.hotkeys.save_monitor.len(), 1);
        assert_eq!(s.hotkeys.save_monitor[r"\\.\DISPLAY2"], "Alt+F2");
        assert_eq!(s.hotkeys.save_all_monitors, "");
    }

    #[test]
    fn one_bad_monitor_key_keeps_the_others() {
        let text = r#"{"hotkeys": {"saveClip": "F8", "overlay": 5, "saveMonitor": {"A": "Alt+F2", "B": 7, "C": "Alt+F3", "D": null}}}"#;
        let (s, dropped) = lenient(text);
        assert!(dropped);
        assert_eq!((s.hotkeys.save_clip.as_str(), s.hotkeys.overlay.as_str()), ("F8", "Alt+Z"));
        let keys: Vec<(&str, &str)> = s.hotkeys.save_monitor.iter().map(|(id, key)| (id.as_str(), key.as_str())).collect();
        assert_eq!(keys, [("A", "Alt+F2"), ("C", "Alt+F3")]);
        let (s, dropped) = lenient(r#"{"hotkeys": {"saveClip": "F8", "saveMonitor": ["Alt+F2"]}}"#);
        assert!(dropped);
        assert_eq!(s.hotkeys.save_clip, "F8");
        assert!(s.hotkeys.save_monitor.is_empty());
    }

    #[test]
    fn a_byte_order_mark_is_skipped() {
        let (s, dropped) = lenient(&format!("\u{feff}{{{KEPT}, \"fps\": 144}}"));
        assert!(!dropped);
        assert_kept(&s);
        assert_eq!(s.fps, 144);
    }
}
