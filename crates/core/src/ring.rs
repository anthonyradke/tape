//! The instant replay buffer: encoded packets in RAM, oldest evicted as new ones arrive. Nothing
//! is written to disk until a clip is saved.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::packet::{Packet, Tracks};

/// Longest gap between keyframes, plus slack. A clip has to start on a keyframe, so the ring
/// keeps this much beyond the replay length.
const KEYFRAME_MARGIN_US: i64 = 3_000_000;
/// A clip right after another must have at least this much new footage, so a double press doesn't
/// leave a file a few frames long.
const MIN_FOLLOW_UP_US: i64 = 1_000_000;

struct Keyframe {
    us: i64,
    /// Packet number since clear, independent of deque wraparound and eviction.
    packet: usize,
    /// Byte offset since clear, used to find the first GOP fitting a new cap.
    byte: u64,
    /// Audio can arrive before the corresponding video. Only skip earlier packets
    /// if their timestamps are all strictly before the start of the clip.
    newest_before_us: i64,
}

// A save shares blocks with the live buffer instead of cloning tens of thousands of
// packet references on the capture lock. A save seals its tail, even if partly full.
const BLOCK: usize = 256;
struct Block {
    packets: VecDeque<(i64, Packet)>,
    /// Absolute packet number of the first physical entry. The live buffer
    /// can start later while a save is still reading the evicted prefix.
    first: usize,
    /// Total bytes received through this block, independent of eviction.
    end_byte: u64,
    /// An upper bound even after removing a prefix. Audio can arrive out of order.
    newest_us: i64,
}

/// Read-only packet blocks for a clip, independent of the live ring.
pub struct Snapshot {
    blocks: Vec<Arc<Block>>,
    skip: usize,
    start: i64,
    end: i64,
    sound_end: i64,
}

impl Snapshot {
    /// Filter after releasing the capture lock. Packets on different tracks can
    /// arrive out of order, particularly the final sound of a saved clip.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Packet> {
        self.blocks.iter().enumerate()
            .flat_map(move |(i, block)| block.packets.iter().skip(if i == 0 { self.skip } else { 0 }))
            .filter_map(move |(us, packet)| {
                let in_time = if packet.track == 0 { *us <= self.end } else { *us < self.sound_end };
                (*us >= self.start && in_time).then_some(packet)
            })
    }
}

#[derive(Default)]
pub struct Ring {
    blocks: VecDeque<Arc<Block>>,
    count: usize,
    first_packet: usize,
    total_bytes: u64,
    /// Only video is guaranteed to arrive in presentation order.
    keyframes: VecDeque<Keyframe>,
    bytes: usize,
    retain_us: i64,
    /// Past this the oldest footage goes even inside the replay length, so a long buffer at a
    /// high bitrate can't take all the RAM. None for no limit.
    max_bytes: Option<usize>,
    newest_us: i64,
    newest_video_us: i64,
    /// How long one video frame lasts.
    frame_us: i64,
    /// Start of the newest packet of each audio track, by track number less one.
    newest_audio_us: Vec<i64>,
    /// Where the previous clip ended. The next clip starts at the first keyframe after it.
    cut_us: Option<i64>,
}

impl Ring {
    pub fn new(seconds: u32) -> Self {
        let mut r = Ring::default();
        r.set_length(seconds);
        r
    }

    pub fn set_length(&mut self, seconds: u32) {
        self.retain_us = seconds as i64 * 1_000_000 + KEYFRAME_MARGIN_US;
        self.evict();
    }

    pub fn set_max_bytes(&mut self, max: Option<usize>) {
        self.max_bytes = max;
        self.evict();
    }

    pub fn clear(&mut self) {
        self.blocks.clear();
        self.count = 0;
        self.first_packet = 0;
        self.total_bytes = 0;
        self.keyframes.clear();
        self.bytes = 0;
        self.newest_us = 0;
        self.newest_video_us = 0;
        self.newest_audio_us.clear();
        self.cut_us = None;
    }

    pub fn push(&mut self, packet: Packet, tracks: &Tracks) {
        let us = packet.micros(tracks.timescale(packet.track));
        if packet.track == 0 {
            if packet.key {
                self.keyframes.push_back(Keyframe {
                    us,
                    packet: self.first_packet + self.count,
                    byte: self.total_bytes,
                    newest_before_us: self.newest_us,
                });
            }
            self.newest_video_us = us;
            self.frame_us = 1_000_000 / tracks.video.fps.max(1) as i64;
        } else {
            let i = packet.track as usize - 1;
            if self.newest_audio_us.len() <= i {
                self.newest_audio_us.resize(i + 1, i64::MIN);
            }
            self.newest_audio_us[i] = self.newest_audio_us[i].max(us);
        }
        self.newest_us = self.newest_us.max(us);
        self.bytes += packet.data.len();
        self.total_bytes += packet.data.len() as u64;
        // Never copy packets back onto the capture thread. Once a save shares
        // the tail it stays immutable and the next packet starts a new block.
        if self.blocks.back().is_none_or(|b| b.packets.len() == BLOCK || Arc::strong_count(b) > 1) {
            self.blocks.push_back(Arc::new(Block {
                packets: VecDeque::with_capacity(BLOCK),
                first: self.first_packet + self.count,
                end_byte: self.total_bytes,
                newest_us: us,
            }));
        }
        let block = Arc::get_mut(self.blocks.back_mut().unwrap()).unwrap();
        block.end_byte = self.total_bytes;
        block.newest_us = block.newest_us.max(us);
        block.packets.push_back((us, packet));
        self.count += 1;
        self.evict();
    }

    /// Keep the last image on screen through this tick, including its sound.
    pub(crate) fn hold_video(&mut self, us: i64) {
        self.newest_video_us = us;
        self.newest_us = self.newest_us.max(us);
        self.evict();
    }

    /// Drop complete blocks by reference. A shared front keeps its old packets
    /// for the save. The next push can release that prefix once the save ends.
    fn discard(&mut self, n: usize) {
        let until = self.first_packet + n;
        self.count -= n;
        while self.keyframes.front().is_some_and(|k| k.packet < until) {
            self.keyframes.pop_front();
        }
        while self.first_packet < until {
            let front = self.blocks.front().unwrap();
            let end = front.first + front.packets.len();
            if end <= until {
                self.bytes = (self.total_bytes - front.end_byte) as usize;
                self.first_packet = end;
                self.blocks.pop_front();
            } else {
                let from = self.first_packet - front.first;
                let to = until - front.first;
                for (_, packet) in front.packets.range(from..to) {
                    self.bytes -= packet.data.len();
                }
                self.first_packet = until;
            }
        }
    }

    fn evict(&mut self) {
        let cutoff = self.newest_us - self.retain_us;
        while let Some(front) = self.blocks.front() {
            if front.newest_us < cutoff {
                self.discard(front.first + front.packets.len() - self.first_packet);
            } else if front.packets[self.first_packet - front.first].0 < cutoff {
                self.discard(1);
            } else {
                break;
            }
        }
        if let Some(max) = self.max_bytes.filter(|&max| self.bytes > max) {
            // Keep the newest GOP even if it alone exceeds the cap.
            let first = self.total_bytes - max as u64;
            let at = self.keyframes.partition_point(|k| k.byte < first);
            if let Some(next) = self.keyframes.get(at).or_else(|| self.keyframes.back()) {
                self.discard(next.packet - self.first_packet);
            }
        }

        // A save may just have released this block. Reclaim expired packets
        // even if the replay length was increased and no more need to go.
        let front = self.blocks.front_mut().filter(|b| b.first < self.first_packet);
        if let Some(block) = front.and_then(Arc::get_mut) {
            block.packets.drain(..self.first_packet - block.first);
            block.first = self.first_packet;
        }
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Seconds a clip saved right now would hold.
    pub fn seconds(&self, window: u32) -> f64 {
        let Some(first) = self.keyframes.front() else { return 0.0 };
        ((self.newest_us - first.us) as f64 / 1e6).min(window as f64)
    }

    /// Seconds a clip saved right now would hold, leaving out what the last clip already has.
    pub fn clip_seconds(&self, window: u32) -> f64 {
        if self.cut_us.is_none() {
            return self.seconds(window);
        }
        let Some(start) = self.clip_start(window, self.newest_us) else { return 0.0 };
        ((self.newest_us - start.us) as f64 / 1e6).min(window as f64)
    }

    /// The newest video frame, the last one in a clip saved now.
    pub fn newest_video_us(&self) -> i64 {
        self.newest_video_us
    }

    /// Whether every audio track has caught up with a clip whose last frame is at `end_us`.
    /// Audio comes out of the mixer at least 150 ms behind the video.
    pub fn audio_reached(&self, end_us: i64, tracks: usize) -> bool {
        let sound_end = end_us + self.frame_us;
        (0..tracks).all(|i| self.newest_audio_us.get(i).is_some_and(|us| *us >= sound_end))
    }

    /// The keyframe at or before the window, or the first one after the last clip if that's later.
    fn clip_start(&self, seconds: u32, end_us: i64) -> Option<&Keyframe> {
        let first = self.cut_us.map_or(0, |cut| self.keyframes.partition_point(|k| k.us <= cut));
        let first_key = self.keyframes.get(first)?;
        let target = end_us - seconds as i64 * 1_000_000;
        let key = if first_key.us >= target {
            first_key
        } else {
            let after = self.keyframes.partition_point(|k| k.us <= target);
            &self.keyframes[after - 1]
        };
        if key.us > end_us || (self.cut_us.is_some() && end_us - key.us < MIN_FOLLOW_UP_US) {
            return None;
        }
        Some(key)
    }

    fn snapshot_offset(&self, start: &Keyframe) -> usize {
        if start.newest_before_us < start.us {
            return start.packet;
        }
        // A packet at or after the start arrived early. Seek back to the last
        // keyframe with a safe prefix, or keep the whole prefix if none qualify.
        let safe = self.keyframes.partition_point(|k| k.newest_before_us < start.us);
        safe.checked_sub(1).map_or(self.first_packet, |i| self.keyframes[i].packet)
    }

    /// The newest `seconds` of everything that isn't already in a clip, starting on a keyframe.
    pub fn snapshot(&self, seconds: u32) -> Vec<Packet> {
        self.snapshot_until(seconds, self.newest_us)
    }

    /// `snapshot` of the `seconds` up to the frame at `end_us`. Its sound runs on to where that
    /// frame ends, which is where the next clip's first frame (the keyframe asked for on saving)
    /// and sound begin, so back-to-back clips join without a gap.
    pub fn snapshot_until(&self, seconds: u32, end_us: i64) -> Vec<Packet> {
        let Some(snapshot) = self.freeze_until(seconds, end_us) else { return Vec::new() };
        let mut packets = Vec::new();
        // Avoid reserving the full history when early audio moved the start
        // back or the caller chose an end well before the latest packet.
        let first = &snapshot.blocks[0].packets[snapshot.skip];
        if first.0 == snapshot.start && end_us >= self.newest_us - KEYFRAME_MARGIN_US {
            packets.reserve_exact(snapshot.blocks.iter().map(|b| b.packets.len()).sum::<usize>() - snapshot.skip);
        }
        packets.extend(snapshot.iter().cloned());
        packets
    }

    /// Keep a stable view of this interval while capture continues, even through eviction or a clear.
    pub fn freeze_until(&self, seconds: u32, end_us: i64) -> Option<Snapshot> {
        let start = self.clip_start(seconds, end_us)?;
        let offset = self.snapshot_offset(start);
        let block = self.blocks.partition_point(|b| b.first + b.packets.len() <= offset);
        let skip = offset - self.blocks[block].first;
        Some(Snapshot {
            blocks: self.blocks.range(block..).cloned().collect(),
            skip,
            start: start.us,
            end: end_us,
            sound_end: end_us + self.frame_us,
        })
    }

    /// Everything so far counts as clipped. Returns the old cut, for `restore_cut`.
    pub fn cut(&mut self) -> Option<i64> {
        self.cut_to(self.newest_video_us)
    }

    /// Everything up to `end_us` counts as clipped. Never moves the cut back, which an earlier
    /// save finishing after a later one would otherwise do. Returns the old cut.
    pub fn cut_to(&mut self, end_us: i64) -> Option<i64> {
        let old = self.cut_us;
        self.cut_us = Some(old.map_or(end_us, |cut| cut.max(end_us)));
        old
    }

    /// Puts back the cut from before a clip that wasn't saved, as long as no other clip has moved
    /// it since: saves run on threads of their own, and undoing a later clip's cut would make the
    /// next clip repeat that one.
    pub fn restore_cut(&mut self, previous: Option<i64>, ours: i64) {
        if self.cut_us == Some(ours) {
            self.cut_us = previous;
        }
    }

    /// Where the last clip ended.
    pub fn cut_us(&self) -> Option<i64> {
        self.cut_us
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::{AudioFormat, Codec, VideoFormat, AUDIO_RATE};
    use std::sync::Arc;

    fn tracks() -> Tracks {
        Tracks {
            video: VideoFormat { codec: Codec::H264, width: 16, height: 16, fps: 10, config: vec![] },
            audio: vec![AudioFormat { name: "a".into(), asc: vec![] }],
        }
    }

    fn fill(ring: &mut Ring, seconds: i64) {
        let t = tracks();
        for frame in 0..seconds * 10 {
            let key = frame % 20 == 0;
            ring.push(Packet { track: 0, pts: frame, key, data: Arc::new(vec![0; 100]) }, &t);
            let pts = frame * AUDIO_RATE as i64 / 10;
            ring.push(Packet { track: 1, pts, key: true, data: Arc::new(vec![0; 10]) }, &t);
        }
    }

    #[test]
    fn shrinking_a_frozen_replay_by_age_or_bytes_retains_the_correct_suffix() {
        let mut ring = Ring::new(180);
        fill(&mut ring, 180);
        let saved = ring.freeze_until(180, ring.newest_video_us()).unwrap();
        assert!(saved.blocks.len() > 10);
        ring.set_length(60);
        assert_eq!(ring.bytes(), 631 * 110); // 631 video and audio pairs, including the 3 s margin
        assert_eq!(ring.snapshot(60)[0].pts, 1180);
        ring.set_max_bytes(Some(4_400));
        assert_eq!(ring.bytes(), 4_400);
        assert_eq!(ring.snapshot(60)[0].pts, 1760);
        assert_eq!(ring.count, 80);
        assert_eq!(saved.iter().count(), 3_600);
        assert_eq!(saved.iter().next().unwrap().pts, 0);
    }

    #[test]
    fn the_next_push_reclaims_a_prefix_released_by_a_save() {
        let mut ring = Ring::new(10);
        fill(&mut ring, 10);
        let saved = ring.freeze_until(10, ring.newest_video_us()).unwrap();
        let old = Arc::downgrade(&saved.iter().next().unwrap().data);
        ring.set_length(3);
        ring.set_length(60);
        let before = ring.bytes();
        assert!(old.upgrade().is_some());
        drop(saved);
        ring.push(Packet { track: 0, pts: 100, key: true, data: Arc::new(vec![0; 100]) }, &tracks());
        assert!(old.upgrade().is_none());
        assert_eq!(ring.bytes(), before + 100);
    }

    #[test]
    fn an_in_flight_save_never_copies_the_front_or_tail_payloads() {
        let t = tracks();
        let mut ring = Ring::new(20);
        fill(&mut ring, 20);
        let held = ring.freeze_until(20, ring.newest_video_us()).unwrap();
        ring.set_length(15);
        let mut later = Vec::new();
        for pts in 200..560 {
            ring.push(Packet { track: 0, pts, key: pts % 20 == 0, data: Arc::new(vec![1; 100]) }, &t);
            if pts % 13 == 5 {
                let end = ring.newest_video_us();
                let expected = scanned_clip(&ring, 15, end).1;
                let snapshot = ring.freeze_until(15, end).unwrap();
                later.push((snapshot, expected));
            }
            if pts == 420 {
                ring.set_max_bytes(Some(5_000));
            }
            if pts == 510 {
                ring.set_max_bytes(None);
            }
            for seconds in [1, 5, 15] {
                let end = ring.newest_video_us();
                let expected = scanned_clip(&ring, seconds, end).1;
                let actual: Vec<_> = ring.snapshot(seconds).iter().map(|p| (p.track, p.pts)).collect();
                assert_eq!(actual, expected, "at {pts} for {seconds}s");
            }
            assert!(held.iter().all(|p| Arc::strong_count(&p.data) == 1));
        }
        for (snapshot, expected) in later {
            assert_eq!(snapshot.iter().map(|p| (p.track, p.pts)).collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn saved_blocks_survive_writes_eviction_and_a_new_session() {
        let t = tracks();
        let mut ring = Ring::new(40);
        fill(&mut ring, 60);
        let end = ring.newest_video_us();
        let expected = scanned_clip(&ring, 40, end).1;
        let short = scanned_clip(&ring, 10, end).1;
        let full = ring.freeze_until(40, end).unwrap();
        let tail = ring.freeze_until(10, end).unwrap();
        assert!(full.blocks.len() > 2);
        assert!(tail.blocks.len() < full.blocks.len());
        // Even overlapping saves only share the block, not each payload.
        assert_eq!(Arc::strong_count(&tail.iter().next().unwrap().data), 1);
        for pts in 600..900 {
            ring.push(Packet { track: 0, pts, key: pts % 20 == 0, data: Arc::new(vec![1; 100]) }, &t);
        }
        ring.set_max_bytes(Some(1));
        ring.clear();
        fill(&mut ring, 5);
        let contents = |s: &Snapshot| s.iter().map(|p| (p.track, p.pts)).collect::<Vec<_>>();
        assert_eq!(contents(&full), expected);
        assert_eq!(contents(&tail), short);
        assert_eq!(tail.iter().next_back().unwrap().pts, short.last().unwrap().1);
        // The new session still obeys the byte cap, keeping only the newest GOP.
        assert_eq!(ring.snapshot(40).len(), 20);
    }

    #[test]
    fn clip_starts_on_keyframe_at_or_before_the_window() {
        let mut ring = Ring::new(10);
        fill(&mut ring, 30);
        let clip = ring.snapshot(10);
        let first = &clip[0];
        assert_eq!(first.track, 0);
        assert!(first.key);
        // Newest frame is 29.9 s, so the window starts at 19.9 s and the keyframe before is 18 s.
        assert_eq!(first.pts, 180);
        assert_eq!(clip.iter().filter(|p| p.track == 0).count(), 120);
    }

    #[test]
    fn audio_from_before_the_keyframe_is_left_out() {
        let mut ring = Ring::new(10);
        fill(&mut ring, 30);
        let clip = ring.snapshot(10);
        let first_audio = clip.iter().find(|p| p.track == 1).unwrap();
        assert_eq!(first_audio.pts, 18 * AUDIO_RATE as i64);
    }

    #[test]
    fn eviction_bounds_memory() {
        let mut ring = Ring::new(10);
        fill(&mut ring, 300);
        // 13 s retained at (100 + 10) bytes * 10 per second.
        assert!(ring.bytes() <= 14 * 1100, "{}", ring.bytes());
    }

    #[test]
    fn short_buffer_returns_everything_from_the_first_keyframe() {
        let mut ring = Ring::new(60);
        fill(&mut ring, 5);
        let clip = ring.snapshot(60);
        assert_eq!(clip.iter().filter(|p| p.track == 0).count(), 50);
        assert_eq!(clip[0].pts, 0);
    }

    #[test]
    fn empty_and_keyframeless_rings_give_nothing() {
        let t = tracks();
        let mut ring = Ring::new(10);
        assert!(ring.snapshot(10).is_empty());
        ring.push(Packet { track: 0, pts: 1, key: false, data: Arc::new(vec![]) }, &t);
        assert!(ring.snapshot(10).is_empty());
        assert_eq!(ring.seconds(10), 0.0);
    }

    #[test]
    fn next_clip_starts_after_the_last_one() {
        let t = tracks();
        let mut ring = Ring::new(10);
        fill(&mut ring, 30);
        ring.cut();
        for frame in 300..330 {
            // 300 is the keyframe the sink asks for after a clip.
            ring.push(Packet { track: 0, pts: frame, key: frame % 20 == 0 || frame == 300, data: Arc::new(vec![0; 100]) }, &t);
        }
        let clip = ring.snapshot(10);
        assert_eq!(clip[0].pts, 300);
        assert_eq!(clip.len(), 30);
        assert!((ring.clip_seconds(10) - 2.9).abs() < 1e-9);
        assert!(ring.seconds(10) >= 10.0, "the buffer itself is still full");
    }

    #[test]
    fn a_clip_longer_than_the_window_after_the_last_one_is_a_normal_clip() {
        let mut ring = Ring::new(10);
        fill(&mut ring, 5);
        ring.cut();
        let t = tracks();
        for frame in 50..300 {
            ring.push(Packet { track: 0, pts: frame, key: frame % 20 == 0, data: Arc::new(vec![0; 100]) }, &t);
        }
        // Newest frame is 29.9 s, as in the first test.
        assert_eq!(ring.snapshot(10)[0].pts, 180);
    }

    #[test]
    fn nothing_new_after_a_clip_gives_nothing() {
        let t = tracks();
        let mut ring = Ring::new(10);
        fill(&mut ring, 30);
        ring.cut();
        assert!(ring.snapshot(10).is_empty());
        assert_eq!(ring.clip_seconds(10), 0.0);
        // A double press: a new keyframe, but barely any footage after it.
        ring.push(Packet { track: 0, pts: 300, key: true, data: Arc::new(vec![]) }, &t);
        ring.push(Packet { track: 0, pts: 301, key: false, data: Arc::new(vec![]) }, &t);
        assert!(ring.snapshot(10).is_empty());
    }

    #[test]
    fn audio_ahead_of_video_at_the_cut_does_not_skip_the_next_keyframe() {
        let t = tracks();
        let mut ring = Ring::new(10);
        fill(&mut ring, 30);
        ring.push(Packet { track: 1, pts: 31 * AUDIO_RATE as i64, key: true, data: Arc::new(vec![]) }, &t);
        ring.cut();
        for frame in 300..320 {
            ring.push(Packet { track: 0, pts: frame, key: frame == 300, data: Arc::new(vec![]) }, &t);
        }
        let clip = ring.snapshot(10);
        assert_eq!(clip.iter().find(|p| p.track == 0).unwrap().pts, 300);
    }

    #[test]
    fn restoring_the_cut_gets_the_footage_back() {
        let mut ring = Ring::new(10);
        fill(&mut ring, 30);
        let before = ring.snapshot(10).len();
        let old = ring.cut();
        ring.restore_cut(old, ring.cut_us().unwrap());
        assert_eq!(ring.snapshot(10).len(), before);
    }

    #[test]
    fn a_failed_clip_leaves_a_later_clips_cut_alone() {
        let t = tracks();
        let mut ring = Ring::new(60);
        fill(&mut ring, 10);
        // Clip A ends at 9.9 s and its save is slow.
        let a_previous = ring.cut_to(9_900_000);
        for frame in 100..200 {
            ring.push(Packet { track: 0, pts: frame, key: frame % 20 == 0, data: Arc::new(vec![]) }, &t);
        }
        // Clip B ends at 19.9 s and is saved, then A fails.
        ring.cut_to(19_900_000);
        ring.restore_cut(a_previous, 9_900_000);
        assert_eq!(ring.cut_us(), Some(19_900_000), "the next clip must not repeat B");
        // B failing too puts its own cut back.
        ring.restore_cut(Some(9_900_000), 19_900_000);
        assert_eq!(ring.cut_us(), Some(9_900_000));
    }

    #[test]
    fn an_earlier_end_never_moves_the_cut_back() {
        let mut ring = Ring::new(60);
        fill(&mut ring, 10);
        ring.cut_to(9_000_000);
        assert_eq!(ring.cut_to(5_000_000), Some(9_000_000));
        assert_eq!(ring.cut_us(), Some(9_000_000));
    }

    /// Video to frame 299 (29.9 s); audio only to 29.75 s, as the mixer delivers it.
    fn fill_with_late_audio(ring: &mut Ring) {
        let t = tracks();
        for frame in 0..300 {
            ring.push(Packet { track: 0, pts: frame, key: frame % 20 == 0, data: Arc::new(vec![0; 100]) }, &t);
        }
        for n in 0..(29_750 * AUDIO_RATE as i64 / 1000) / 1024 {
            ring.push(Packet { track: 1, pts: n * 1024, key: true, data: Arc::new(vec![0; 10]) }, &t);
        }
    }

    fn push_audio_until(ring: &mut Ring, until_us: i64) {
        let t = tracks();
        let first = ring.newest_audio_us[0] * AUDIO_RATE as i64 / 1_000_000 / 1024 + 1;
        for n in first.. {
            let p = Packet { track: 1, pts: n * 1024, key: true, data: Arc::new(vec![0; 10]) };
            let us = p.micros(AUDIO_RATE);
            ring.push(p, &t);
            if us >= until_us {
                break;
            }
        }
    }

    #[test]
    fn a_clip_waits_for_audio_to_reach_its_end() {
        let mut ring = Ring::new(10);
        fill_with_late_audio(&mut ring);
        let end = ring.newest_video_us();
        assert_eq!(end, 29_900_000);
        assert!(!ring.audio_reached(end, 1));
        assert!(ring.audio_reached(end, 0), "no audio tracks, nothing to wait for");
        // The last frame lasts 100 ms, and its sound with it.
        push_audio_until(&mut ring, end + 90_000);
        assert!(!ring.audio_reached(end, 1));
        push_audio_until(&mut ring, end + 100_000);
        assert!(ring.audio_reached(end, 1));
    }

    #[test]
    fn back_to_back_clips_keep_the_audio_at_the_join() {
        let t = tracks();
        let mut ring = Ring::new(60);
        fill_with_late_audio(&mut ring);
        let end = ring.newest_video_us();
        // Frames after the save, starting with the keyframe it asks for, arrive while it waits.
        for frame in 300..305 {
            ring.push(Packet { track: 0, pts: frame, key: frame == 300, data: Arc::new(vec![0; 100]) }, &t);
        }
        push_audio_until(&mut ring, end + 100_000);
        assert!(ring.audio_reached(end, 1));
        let first = ring.snapshot_until(60, end);
        ring.cut_to(end);
        assert_eq!(first.iter().rfind(|p| p.track == 0).unwrap().pts, 299, "no frame after the end");

        for frame in 305..330 {
            ring.push(Packet { track: 0, pts: frame, key: false, data: Arc::new(vec![0; 100]) }, &t);
        }
        push_audio_until(&mut ring, 33_000_000);
        let second = ring.snapshot_until(60, ring.newest_video_us());
        assert_eq!(second[0].pts, 300, "the next clip starts on the keyframe after the end");
        // The sound of the two clips is one unbroken run of packets, ending and starting at 30 s.
        let last = first.iter().rfind(|p| p.track == 1).unwrap();
        let next = second.iter().find(|p| p.track == 1).unwrap();
        assert_eq!(next.pts, last.pts + 1024);
        assert!(last.micros(AUDIO_RATE) < 30_000_000 && next.micros(AUDIO_RATE) >= 30_000_000);
    }

    #[test]
    fn clearing_forgets_the_cut() {
        let t = tracks();
        let mut ring = Ring::new(10);
        fill(&mut ring, 30);
        ring.cut();
        ring.clear();
        ring.push(Packet { track: 0, pts: 1, key: true, data: Arc::new(vec![]) }, &t);
        assert_eq!(ring.snapshot(10).len(), 1);
    }

    #[test]
    fn early_audio_does_not_hide_the_next_keyframe_or_lose_sound_at_the_boundary() {
        let t = tracks();
        let mut ring = Ring::new(10);
        let rate = i64::from(AUDIO_RATE);
        for (track, pts) in [
            (0, 0), (1, 4 * rate), (0, 20), (1, 5 * rate + rate / 10),
            (0, 40), (0, 50), (0, 60), (1, 5 * rate + rate / 10 - 1),
        ] {
            ring.push(Packet { track, pts, key: true, data: Arc::default() }, &t);
        }
        ring.cut_to(3_900_000);
        // The first audio packet arrived two keyframes early. The next is exactly
        // at the exclusive sound end, before the clip's first video in the deque.
        let clip = ring.snapshot_until(10, 5_000_000);
        let got: Vec<_> = clip.iter().map(|p| (p.track, p.pts)).collect();
        assert_eq!(got, [(1, 4 * rate), (0, 40), (0, 50), (1, 5 * rate + rate / 10 - 1)]);
        assert!(ring.snapshot_until(10, 4_999_999).is_empty());
    }

    // A full scan independent of the keyframe index. Arrival order is significant,
    // including audio from before the keyframe that belongs in the clip.
    fn scanned_clip(ring: &Ring, seconds: u32, end: i64) -> (f64, Vec<(u8, i64)>) {
        let target = end - i64::from(seconds) * 1_000_000;
        let mut start = None;
        let skip = ring.blocks.front().map_or(0, |b| ring.first_packet - b.first);
        for &(us, ref packet) in ring.blocks.iter().flat_map(|b| b.packets.iter()).skip(skip) {
            if packet.track != 0 || !packet.key || us > end || ring.cut_us.is_some_and(|cut| us <= cut) {
                continue;
            }
            if start.is_none() || us <= target {
                start = Some(us);
            }
        }
        let Some(start) = start else { return (0.0, vec![]) };
        if ring.cut_us.is_some() && end - start < MIN_FOLLOW_UP_US {
            return (0.0, vec![]);
        }
        let mut packets = Vec::new();
        for (us, p) in ring.blocks.iter().flat_map(|b| b.packets.iter()).skip(skip) {
            let limit = if p.track == 0 { end } else { end + ring.frame_us - 1 };
            if (start..=limit).contains(us) {
                packets.push((p.track, p.pts));
            }
        }
        (((end - start) as f64 / 1e6).min(seconds as f64), packets)
    }

    #[test]
    fn indexed_clips_match_a_full_scan_as_the_ring_wraps() {
        let mut t = tracks();
        t.audio.push(t.audio[0].clone());
        let mut ring = Ring::new(8);
        let mut previous = None;
        for tick in 0..1500 {
            match tick % 250 {
                37 => previous = ring.cut(),
                64 => ring.restore_cut(previous, ring.cut_us().unwrap()),
                84 => {
                    ring.cut();
                }
                130 => ring.set_length(2),
                165 => ring.set_length(8),
                190 => ring.set_max_bytes(Some(250)),
                205 => ring.set_max_bytes(Some(1)),
                240 => ring.set_max_bytes(None),
                _ => {}
            }
            if tick == 750 {
                ring.clear();
            }
            let key = tick % 17 == 0;
            if key || tick % 5 == 0 {
                ring.push(Packet { track: 0, pts: tick, key, data: Arc::new(vec![0; 32]) }, &t);
            } else {
                ring.hold_video(tick * 100_000);
            }
            // Two tracks at different offsets, with bursts of very early and late packets.
            for (track, offset) in [(1, tick % 23 - 12), (2, 4 - tick % 7)] {
                let pts = (tick + offset) * i64::from(AUDIO_RATE) / 10;
                ring.push(Packet { track, pts, key: true, data: Arc::new(vec![0; 8]) }, &t);
            }
            if tick % 7 == 0 {
                for seconds in [0, 1, 3, 8] {
                    for end in [ring.newest_us, ring.newest_video_us, ring.newest_video_us - 1_900_000] {
                        let (duration, expected) = scanned_clip(&ring, seconds, end);
                        let clip = ring.snapshot_until(seconds, end);
                        let got: Vec<_> = clip.iter().map(|p| (p.track, p.pts)).collect();
                        assert_eq!(got, expected, "tick {tick}, end {end}, window {seconds}");
                        if end == ring.newest_us {
                            assert_eq!(ring.clip_seconds(seconds), duration);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_byte_limit_evicts_whole_gops_from_the_front() {
        let mut ring = Ring::new(60);
        ring.set_max_bytes(Some(5_000));
        fill(&mut ring, 30);
        assert!(ring.bytes() <= 5_000, "{}", ring.bytes());
        // GOPs are 2 s of 1100 bytes a second: 4 s fit, starting on a keyframe.
        assert_eq!(ring.bytes(), 4_400);
        let (_, first) = ring.blocks.front().unwrap().packets.front().unwrap();
        assert!(first.track == 0 && first.key, "the buffer must start on a keyframe");
        assert_eq!(ring.snapshot(60)[0].pts, 260);
        assert!((ring.seconds(60) - 3.9).abs() < 1e-9);
    }

    #[test]
    fn a_byte_limit_below_one_gop_keeps_the_newest() {
        let mut ring = Ring::new(60);
        fill(&mut ring, 30);
        ring.set_max_bytes(Some(10));
        assert_eq!(ring.snapshot(60)[0].pts, 280);
        assert_eq!(ring.bytes(), 2_200);
    }

    #[test]
    fn mixed_eviction_matches_a_linear_search_for_the_next_gop() {
        let t = tracks();
        for limit in [0, 600, 1_400, 2_000, 4_000] {
            let mut ring = Ring::new(2);
            ring.set_max_bytes(Some(limit));
            let mut expected = VecDeque::new();
            let mut bytes = 0;
            for i in 0..1200 {
                let track = (i % 2) as u8;
                let pts = if track == 0 { i / 2 } else { (i / 2 - 2) * i64::from(AUDIO_RATE) / 10 };
                let key = track != 0 || i % 34 == 0;
                let size = (i % 37 + 1) as usize;
                let p = Packet { track, pts, key, data: Arc::new(vec![0; size]) };
                let us = p.micros(t.timescale(track));
                ring.push(p, &t);
                expected.push_back((us, track == 0 && key, size));
                bytes += size;
                let cutoff = ring.newest_us - ring.retain_us;
                while expected.front().is_some_and(|(us, _, _)| *us < cutoff) {
                    bytes -= expected.pop_front().unwrap().2;
                }
                while bytes > limit {
                    let Some(n) = expected.iter().skip(1).position(|(_, key, _)| *key) else { break };
                    for (_, _, size) in expected.drain(..=n) {
                        bytes -= size;
                    }
                }
                assert_eq!((ring.bytes(), ring.count), (bytes, expected.len()), "packet {i}, cap {limit}");
            }
        }
    }

    #[test]
    fn shortening_the_replay_frees_memory_now() {
        let mut ring = Ring::new(60);
        fill(&mut ring, 60);
        let before = ring.bytes();
        ring.set_length(5);
        assert!(ring.bytes() < before / 3);
    }
}
