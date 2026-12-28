use std::io::{self, Seek, SeekFrom, Write};
use std::sync::Arc;

use super::boxes::{bx, ftyp, full, moov, moov_with, Kind, Put, Table};
use super::chapters;
use crate::packet::{from_micros, Packet, Tracks};

const SYNC_FLAGS: u32 = 0x0200_0000;
const NON_SYNC_FLAGS: u32 = 0x0101_0000;
/// A fragment closes at the first keyframe after this long, which is how much a crash can lose.
const FRAGMENT_SECONDS: i64 = 2;

fn bad_input(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, what)
}

fn tables(tracks: &Tracks) -> io::Result<Vec<Table>> {
    let v = &tracks.video;
    if v.fps == 0 || v.width > u16::MAX as u32 || v.height > u16::MAX as u32 {
        return Err(bad_input("invalid video format"));
    }
    let video = Kind::Video { codec: v.codec, width: v.width, height: v.height, config: v.config.clone() };
    let mut out = vec![Table::new(video, "Video".into(), v.fps)];
    for a in &tracks.audio {
        // esds uses a one-byte descriptor length (7 payload bits).
        if a.asc.len() > 127 - 23 {
            return Err(bad_input("audio configuration too large"));
        }
        out.push(Table::new(Kind::Audio { asc: a.asc.clone() }, a.name.clone(), crate::packet::AUDIO_RATE));
    }
    Ok(out)
}

struct Sample {
    duration: u32,
    key: bool,
    data: Arc<Vec<u8>>,
}

struct TrackState {
    table: Table,
    /// Pts on the engine timeline of movie time zero, in this track's timescale.
    origin: i64,
    fragment: Vec<Sample>,
    /// Newest sample, held back because its duration is the gap to the next one.
    held: Option<(i64, bool, Arc<Vec<u8>>)>,
    /// Decode time of the first sample in `fragment`.
    fragment_start: i64,
    started: bool,
}

/// Streaming writer for recordings. Packets for one track must arrive in order, and the first
/// packet must be a video keyframe.
pub struct Mp4Writer<W: Write + Seek> {
    out: W,
    tracks: Vec<TrackState>,
    origin_us: Option<i64>,
    pos: u64,
    init_moov_at: u64,
    /// The fragmented header's moov after its type, rewritten unchanged when finishing.
    init_moov_body: Vec<u8>,
    mdat_header_at: u64,
    sequence: u32,
    fragment_video_ticks: i64,
    video_ticks_per_fragment: i64,
    bytes: u64,
    /// A write failed part way, so the sample tables no longer match the file.
    failed: bool,
    /// Engine times in microseconds of the markers set during this file, which become chapters.
    markers: Vec<i64>,
}

impl<W: Write + Seek> Mp4Writer<W> {
    pub fn new(mut out: W, tracks: &Tracks) -> io::Result<Self> {
        let tables = tables(tracks)?;
        let mut head = Vec::new();
        ftyp(&mut head, tracks.video.codec);
        let init_moov_at = head.len() as u64;
        moov(&mut head, &tables, true);
        let mdat_header_at = head.len() as u64;
        bx(&mut head, b"free", |o| o.zeros(8));
        out.write_all(&head)?;
        out.flush()?;
        Ok(Mp4Writer {
            init_moov_body: head[init_moov_at as usize + 8..mdat_header_at as usize].to_vec(),
            pos: head.len() as u64,
            video_ticks_per_fragment: FRAGMENT_SECONDS * tracks.video.fps as i64,
            tracks: tables
                .into_iter()
                .map(|table| TrackState {
                    origin: 0,
                    fragment: Vec::new(),
                    held: None,
                    fragment_start: 0,
                    started: false,
                    table,
                })
                .collect(),
            out,
            origin_us: None,
            init_moov_at,
            mdat_header_at,
            sequence: 0,
            fragment_video_ticks: 0,
            bytes: 0,
            failed: false,
            markers: Vec::new(),
        })
    }

    /// Markers at these engine times (microseconds, on the same timeline as the packets), written
    /// as chapters "Marker 1", "Marker 2"... when the file is finished. Times from before the
    /// file's first frame are left out, so a file split off from a recording keeps only its own.
    pub fn set_markers(&mut self, mut at_us: Vec<i64>) {
        at_us.sort_unstable();
        self.markers = at_us;
    }

    fn chapters(&self) -> Vec<(f64, String)> {
        let Some(origin) = self.origin_us else { return Vec::new() };
        let seconds: Vec<f64> = self.markers.iter().filter(|&&us| us >= origin).map(|&us| (us - origin) as f64 / 1e6).collect();
        chapters::markers(&seconds)
    }

    /// Bytes of media written so far.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Calls `sync` to get every fragment written so far onto the disk. Worth doing each time
    /// `bytes` grows, which is when a fragment has just been written and flushed.
    pub fn sync_with(&mut self, sync: impl FnOnce(&mut W) -> io::Result<()>) -> io::Result<()> {
        self.check()?;
        sync(&mut self.out)
    }

    /// After an error every later call fails too: what is on disk is then only the fragments
    /// written before it, which still play, and anything more would point at the wrong bytes.
    pub fn push(&mut self, packet: &Packet, timescale: u32) -> io::Result<()> {
        self.check()?;
        if timescale == 0 || packet.track as usize >= self.tracks.len() || packet.data.len() > u32::MAX as usize {
            return Err(bad_input("invalid media packet"));
        }
        let us = packet.micros(timescale);
        let origin_us = match self.origin_us {
            Some(o) => o,
            None if packet.track == 0 && packet.key => {
                self.origin_us = Some(us);
                self.tracks[0].origin = packet.pts;
                for t in &mut self.tracks[1..] {
                    t.origin = from_micros(us, t.table.timescale);
                }
                us
            }
            None => return Ok(()),
        };
        if us < origin_us {
            return Ok(());
        }
        let t = &mut self.tracks[packet.track as usize];
        if let Some((pts, key, data)) = t.held.take() {
            let duration = packet.pts.saturating_sub(pts).clamp(1, u32::MAX as i64) as u32;
            t.fragment.push(Sample { duration, key, data });
            if packet.track == 0 {
                self.fragment_video_ticks += duration as i64;
            }
        }
        // Tested after the frame before this one is counted, so a fragment is one GOP when the
        // keyframes are FRAGMENT_SECONDS apart, not two.
        let cut = packet.track == 0 && packet.key && self.fragment_video_ticks >= self.video_ticks_per_fragment;
        let t = &mut self.tracks[packet.track as usize];
        if !t.started {
            t.started = true;
            t.table.start = packet.pts.saturating_sub(t.origin).max(0);
            t.fragment_start = t.table.start;
        }
        t.held = Some((packet.pts, packet.key, packet.data.clone()));
        if cut {
            self.flush_fragment()?;
        }
        Ok(())
    }

    fn check(&self) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::other("an earlier write to this file failed"));
        }
        Ok(())
    }

    /// The tables are updated as the samples go out, so a failure part way marks the writer
    /// failed rather than leaving tables that point past what reached the disk.
    fn flush_fragment(&mut self) -> io::Result<()> {
        let result = self.write_fragment();
        self.failed |= result.is_err();
        result
    }

    fn write_fragment(&mut self) -> io::Result<()> {
        if self.tracks.iter().all(|t| t.fragment.is_empty()) {
            return Ok(());
        }
        self.sequence = self.sequence.checked_add(1).ok_or_else(|| bad_input("too many fragments"))?;
        let (moof, payload) = self.moof()?;

        let moof_at = self.pos;
        self.out.write_all(&moof)?;
        self.out.write_all(&(payload as u32 + 8).to_be_bytes())?;
        self.out.write_all(b"mdat")?;
        let mut at = moof_at + moof.len() as u64 + 8;
        for t in &mut self.tracks {
            if t.fragment.is_empty() {
                continue;
            }
            t.table.chunks.push((at, t.fragment.len() as u32));
            for s in t.fragment.drain(..) {
                self.out.write_all(&s.data)?;
                at += s.data.len() as u64;
                t.table.add_sample(s.duration, s.data.len() as u32, s.key);
                t.fragment_start += s.duration as i64;
            }
        }
        self.out.flush()?;
        self.pos = at;
        self.bytes += payload;
        self.fragment_video_ticks = 0;
        Ok(())
    }

    fn moof(&self) -> io::Result<(Vec<u8>, u64)> {
        let mut out = Vec::new();
        let mut offsets = Vec::with_capacity(self.tracks.len());
        let mut payload = 0u64;
        bx(&mut out, b"moof", |o| {
            full(o, b"mfhd", 0, 0, |o| o.u32(self.sequence));
            for (i, t) in self.tracks.iter().enumerate() {
                if t.fragment.is_empty() {
                    continue;
                }
                bx(o, b"traf", |o| {
                    full(o, b"tfhd", 0, 0x02_0000, |o| o.u32(i as u32 + 1));
                    full(o, b"tfdt", 1, 0, |o| o.u64(t.fragment_start as u64));
                    full(o, b"trun", 0, 0x000701, |o| {
                        o.u32(t.fragment.len() as u32);
                        offsets.push((o.len(), payload));
                        o.u32(0);
                        for s in &t.fragment {
                            payload += s.data.len() as u64;
                            o.u32(s.duration);
                            o.u32(s.data.len() as u32);
                            o.u32(if s.key { SYNC_FLAGS } else { NON_SYNC_FLAGS });
                        }
                    });
                });
            }
        });
        // trun uses a signed 32-bit offset from the start of moof, and this mdat has an
        // eight-byte header. Check both before writing any part of the fragment.
        if payload > u32::MAX as u64 - 8 || out.len() > u32::MAX as usize {
            return Err(bad_input("fragment too large"));
        }
        for (at, relative) in offsets {
            let offset = i32::try_from(out.len() as u64 + 8 + relative).map_err(|_| bad_input("fragment offset too large"))?;
            out[at..at + 4].copy_from_slice(&offset.to_be_bytes());
        }
        Ok((out, payload))
    }

    /// Writes the final index. Leaves an ordinary MP4: the fragments become opaque bytes inside
    /// one large `mdat` and the normal `moov` at the end points straight at the samples. Returns
    /// the file's final size, which includes the last fragment written here.
    pub fn finish(self) -> io::Result<(W, u64)> {
        self.finish_with(|_| Ok(()))
    }

    /// `finish`, calling `sync` to get everything written so far onto the disk before the header
    /// changes that switch to the final index, and again after them.
    pub fn finish_with(mut self, mut sync: impl FnMut(&mut W) -> io::Result<()>) -> io::Result<(W, u64)> {
        self.check()?;
        for t in &mut self.tracks {
            if let Some((_, key, data)) = t.held.take() {
                // A gap before the last picture doesn't repeat after it. The
                // mixer drains through exactly one video tick past that picture.
                let duration = if matches!(t.table.kind, Kind::Video { .. }) { 1 } else { crate::packet::AAC_FRAME as u32 };
                t.fragment.push(Sample { duration, key, data });
            }
        }
        self.flush_fragment()?;

        let chapters = chapters::udta(&self.chapters());
        let tables: Vec<Table> = self.tracks.into_iter().map(|t| t.table).collect();
        let mut index = Vec::new();
        moov_with(&mut index, &tables, false, &chapters);
        self.out.write_all(&index)?;
        self.out.flush()?;
        let size = self.pos + index.len() as u64;
        // Until here the file is the fragmented one with an unused box at the end. The index has to
        // be on the disk before the headers point at it, or a power cut could keep only the edit.
        sync(&mut self.out)?;

        // Both edits in one write, since they sit next to each other: the fragmented moov becomes
        // padding and the padding after it becomes the header of one mdat over all fragments.
        // Either one alone leaves a file with no playable frames.
        let mdat_size = self.pos - self.mdat_header_at;
        let mut edit = Vec::with_capacity(self.init_moov_body.len() + 20);
        edit.extend_from_slice(b"free");
        edit.extend_from_slice(&self.init_moov_body);
        edit.u32(1);
        edit.extend_from_slice(b"mdat");
        edit.u64(mdat_size);
        self.out.seek(SeekFrom::Start(self.init_moov_at + 4))?;
        self.out.write_all(&edit)?;
        self.out.flush()?;
        sync(&mut self.out)?;
        Ok((self.out, size))
    }
}

/// Writes a finished clip with `moov` first. `packets` must start on a video keyframe.
pub fn write_clip<W: Write>(out: W, tracks: &Tracks, packets: &[Packet]) -> io::Result<u64> {
    write_clip_until(out, tracks, packets, None)
}

pub(crate) fn write_clip_until<'a, W: Write>(
    mut out: W,
    tracks: &Tracks,
    packets: impl IntoIterator<Item = &'a Packet>,
    end_us: Option<i64>,
) -> io::Result<u64> {
    let mut tables = tables(tracks)?;
    let mut by_track: Vec<Vec<&Packet>> = vec![Vec::new(); tables.len()];
    for p in packets {
        let list = by_track.get_mut(p.track as usize).ok_or_else(|| bad_input("unknown track"))?;
        list.push(p);
    }
    let Some(first) = by_track[0].first() else {
        return Err(bad_input("clip has no video"));
    };
    let origin_us = first.micros(tracks.video.fps);

    // Drop audio from before the first frame and fix each track's start.
    for (i, list) in by_track.iter_mut().enumerate().skip(1) {
        let ts = tables[i].timescale;
        let skip = list.partition_point(|p| p.micros(ts) < origin_us);
        list.drain(..skip);
        if let Some(p) = list.first() {
            tables[i].start = p.pts.saturating_sub(from_micros(origin_us, ts)).max(0);
        }
    }

    for (i, list) in by_track.iter().enumerate() {
        let table = &mut tables[i];
        table.sizes.reserve_exact(list.len());
        let mut last = if i == 0 { 1 } else { crate::packet::AAC_FRAME as u32 };
        for (n, p) in list.iter().enumerate() {
            let duration = match list.get(n + 1) {
                Some(next) => next.pts.saturating_sub(p.pts).clamp(1, u32::MAX as i64) as u32,
                // A replay can end mid-hold. The previous gap says nothing about
                // this one. Undo the rounding down in to_micros and include the last tick.
                None if i == 0 => end_us.map_or(last, |end| {
                    let last_pts = from_micros(end.saturating_add(1), tracks.video.fps);
                    last_pts.saturating_sub(p.pts).saturating_add(1).clamp(1, u32::MAX as i64) as u32
                }),
                None => last,
            };
            last = duration;
            let size = u32::try_from(p.data.len()).map_err(|_| bad_input("sample too large"))?;
            table.add_sample(duration, size, p.key);
        }
    }

    // Chunks in file order: every track's samples up to each keyframe. Packets on a track
    // arrive in timestamp order. Work out the offsets relative to the start of mdat once.
    let mut order: Vec<(usize, usize, usize)> = Vec::new();
    let mut next = vec![0usize; by_track.len()];
    let mut payload = 0u64;
    let boundaries = by_track[0].iter().filter(|p| p.key).skip(1).map(|p| p.micros(tracks.video.fps));
    for end in boundaries.map(Some).chain([None]) {
        for (i, list) in by_track.iter().enumerate() {
            let t = &mut tables[i];
            let from = next[i];
            let to = end.map_or(list.len(), |end| from + list[from..].partition_point(|p| p.micros(t.timescale) < end));
            if to > from {
                order.push((i, from, to));
                t.chunks.push((payload, (to - from) as u32));
                payload += t.sizes[from..to].iter().map(|&s| s as u64).sum::<u64>();
                next[i] = to;
            }
        }
    }

    let mut prefix = Vec::new();
    ftyp(&mut prefix, tracks.video.codec);
    let mut index = super::faststart::front_index(prefix.len() as u64, payload, |wide| {
        for t in &mut tables {
            t.wide = wide;
        }
        let mut index = Vec::new();
        moov(&mut index, &tables, false);
        Ok(index)
    })?;
    index.u32(1);
    index.extend_from_slice(b"mdat");
    index.u64(payload + 16);
    out.write_all(&prefix)?;
    out.write_all(&index)?;
    for &(i, from, to) in &order {
        for p in &by_track[i][from..to] {
            out.write_all(&p.data)?;
        }
    }
    out.flush()?;
    Ok(prefix.len() as u64 + index.len() as u64 + payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::{AudioFormat, Codec, VideoFormat};
    use std::cell::RefCell;
    use std::io::Cursor;
    use std::rc::Rc;

    /// A file whose writes fail once at `room` bytes, as when the disk fills and space is freed
    /// again, or a USB drive drops out for a moment. The bytes stay readable after the writer is
    /// gone.
    struct Disk {
        file: Rc<RefCell<Cursor<Vec<u8>>>>,
        room: u64,
    }

    impl Write for Disk {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut file = self.file.borrow_mut();
            let left = self.room.saturating_sub(file.position()) as usize;
            if left == 0 {
                self.room = u64::MAX;
                return Err(io::Error::other("disk full"));
            }
            file.write(&buf[..buf.len().min(left)])
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Seek for Disk {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.file.borrow_mut().seek(to)
        }
    }

    pub(super) fn tracks() -> Tracks {
        Tracks {
            video: VideoFormat { codec: Codec::H264, width: 16, height: 16, fps: 10, config: vec![1, 0x64, 0, 0x1f, 0xff, 0xe0, 0] },
            audio: vec![AudioFormat { name: "a".into(), asc: vec![0x11, 0x90] }],
        }
    }

    pub(super) fn frame(n: i64) -> Packet {
        Packet { track: 0, pts: n, key: n % 20 == 0, data: Arc::new(vec![n as u8; 500]) }
    }

    fn top_level(data: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        let mut i = 0usize;
        while i + 8 <= data.len() {
            let mut size = u32::from_be_bytes(data[i..i + 4].try_into().unwrap()) as u64;
            if size == 1 {
                size = u64::from_be_bytes(data[i + 8..i + 16].try_into().unwrap());
            }
            out.push(String::from_utf8_lossy(&data[i + 4..i + 8]).into_owned());
            if size < 8 {
                break;
            }
            i += size as usize;
        }
        out
    }

    #[test]
    fn recording_does_not_repeat_a_gap_before_the_last_frame() {
        let mut t = tracks();
        t.video.fps = 60;
        let mut w = Mp4Writer::new(Cursor::new(Vec::new()), &t).unwrap();
        for n in (0..60).chain([65]) {
            w.push(&frame(n), 60).unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gap.mp4");
        let (recording, _) = w.finish().unwrap();
        std::fs::write(&path, recording.into_inner()).unwrap();
        assert!((crate::mp4::trim::info(&path).unwrap().duration - 66.0 / 60.0).abs() < 1e-9);
    }

    #[test]
    fn variable_rate_recordings_clips_and_cuts_keep_the_capture_clock() {
        use crate::mp4::trim::{capture_fps, info, trim};
        let dir = std::env::temp_dir().join(format!("tape-clock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
            let mut t = tracks();
            t.video.fps = 120;
            t.video.codec = codec;
            let packets: Vec<_> = [0, 1, 2, 120, 121, 239, 240, 241, 359, 360, 479, 480, 481].into_iter().map(|n| {
                Packet { key: n % 240 == 0, ..frame(n) }
            }).collect();
            let path = dir.join(format!("{codec:?}.mp4"));
            let cut = dir.join(format!("{codec:?}-cut.mp4"));
            let mut clip = Vec::new();
            let size = write_clip(&mut clip, &t, &packets).unwrap();
            assert_eq!(size as usize, clip.len());
            std::fs::write(&path, &clip).unwrap();
            assert_eq!(capture_fps(&path), Some(120));
            let timing = info(&path).unwrap();
            assert_eq!(timing.keyframes, [0.0, 2.0, 4.0]);
            assert!((timing.duration - 482.0 / 120.0).abs() < 1e-9);
            let mut w = Mp4Writer::new(Cursor::new(Vec::new()), &t).unwrap();
            for p in &packets {
                w.push(p, 120).unwrap();
            }
            std::fs::write(&path, w.out.get_ref()).unwrap();
            assert_eq!(capture_fps(&path), None, "unfinished");
            w.set_markers(vec![500_000, 2_250_000]);
            let (recording, bytes) = w.finish().unwrap();
            assert_eq!(bytes as usize, recording.get_ref().len());
            std::fs::write(&path, recording.into_inner()).unwrap();
            assert_eq!(capture_fps(&path), Some(120));
            assert_eq!(info(&path).unwrap().markers, [0.5, 2.25]);
            // The frame at 3 s is held to tick 479. Cutting during the hold keeps the duration.
            let (begin, end) = trim(&path, &cut, 2.5, 3.1).unwrap();
            assert_eq!(begin, 2.0);
            assert!((end - 479.0 / 120.0).abs() < 1e-9);
            assert_eq!(capture_fps(&cut), Some(120));
            let kept = info(&cut).unwrap();
            assert!((kept.duration - (end - begin)).abs() < 1e-9);
            assert_eq!(kept.markers, [0.25]);
            clip[8] ^= 1;
            std::fs::write(&path, clip).unwrap();
            assert_eq!(capture_fps(&path), None, "another muxer's file type");
        }
    }

    #[test]
    fn large_clips_use_co64_and_oversized_fragments_are_refused_before_writing() {
        // One shared allocation represents 4 GiB of payload. Keep just the header in memory.
        #[derive(Default)]
        struct Head {
            data: Vec<u8>,
            len: u64,
        }

        impl Write for Head {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if self.data.len() < 32_768 {
                    self.data.extend_from_slice(&buf[..buf.len().min(32_768 - self.data.len())]);
                }
                self.len += buf.len() as u64;
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let t = tracks();
        let data = Arc::new(vec![0; 1 << 20]);
        let packets: Vec<_> = (0..=4096).map(|n| Packet { track: 0, pts: n, key: n % 4096 == 0, data: data.clone() }).collect();
        let mut head = Head::default();
        let written = write_clip(&mut head, &t, &packets).unwrap();
        assert_eq!(written, head.len);
        let at = head.data.windows(4).position(|b| b == b"co64").unwrap() + 12;
        let first = u64::from_be_bytes(head.data[at..at + 8].try_into().unwrap());
        let second = u64::from_be_bytes(head.data[at + 8..at + 16].try_into().unwrap());
        assert_eq!(first, written - (4097 << 20));
        assert_eq!(second, first + (1u64 << 32));

        for (count, audio) in [(4096, false), (2048, true)] {
            let file = Rc::new(RefCell::new(Cursor::new(Vec::new())));
            let mut w = Mp4Writer::new(Disk { file: file.clone(), room: 100_000 }, &t).unwrap();
            let initial = file.borrow().get_ref().len();
            for p in &packets[..count] {
                w.push(p, 10).unwrap();
            }
            if audio {
                // A second track needs a signed trun offset after 2 GiB of video.
                w.push(&Packet { track: 1, ..frame(0) }, 48_000).unwrap();
            }
            assert_eq!(w.finish().err().unwrap().kind(), io::ErrorKind::InvalidInput);
            assert_eq!(file.borrow().get_ref().len(), initial);
        }
    }

    #[test]
    fn invalid_tracks_and_packets_do_not_panic_or_write_a_clip() {
        let mut t = tracks();
        let mut bytes = Vec::new();
        t.video.fps = 0;
        assert!(Mp4Writer::new(Cursor::new(Vec::new()), &t).is_err());
        assert!(write_clip(&mut bytes, &t, &[frame(0)]).is_err());
        t.video.fps = 60;
        let mut w = Mp4Writer::new(Cursor::new(Vec::new()), &t).unwrap();
        let unknown = Packet { track: 7, ..frame(0) };
        assert!(w.push(&frame(0), 0).is_err());
        assert!(w.push(&unknown, 60).is_err());
        assert!(write_clip(&mut bytes, &t, &[frame(0), unknown]).is_err());
        assert!(bytes.is_empty());
    }

    #[test]
    fn syncing_as_bytes_grows_covers_every_fragment() {
        let t = tracks();
        let mut w = Mp4Writer::new(Cursor::new(Vec::new()), &t).unwrap();
        let mut synced = 0;
        let mut states = Vec::new();
        for n in 0..70 {
            w.push(&frame(n), 10).unwrap();
            if w.bytes() > synced {
                synced = w.bytes();
                w.sync_with(|out| {
                    states.push(top_level(out.get_ref()));
                    Ok(())
                })
                .unwrap();
            }
        }
        let fragments: Vec<usize> = states.iter().map(|s| s.iter().filter(|b| *b == "mdat").count()).collect();
        assert_eq!(fragments, [1, 2, 3]);
        assert!(w.sync_with(|_| Err(io::Error::other("no"))).is_err());
        assert!(w.finish().is_ok(), "a failed sync doesn't fail the file");
    }

    #[test]
    fn a_failed_write_leaves_the_fragments_alone() {
        let file = Rc::new(RefCell::new(Cursor::new(Vec::new())));
        let t = tracks();
        let mut w = Mp4Writer::new(Disk { file: file.clone(), room: 30_000 }, &t).unwrap();
        // 2 s fragments of 20 frames, 10 kB each: the third fragment hits the error. Writes work
        // again afterwards, which is what would let a finish write a wrong index.
        let mut failed_at = None;
        for n in 0..100 {
            if w.push(&frame(n), 10).is_err() {
                failed_at = Some(n);
                break;
            }
        }
        let failed_at = failed_at.expect("the disk never filled");
        assert!(w.push(&frame(failed_at + 1), 10).is_err(), "later writes must fail too");
        assert!(w.finish().is_err(), "finishing must be refused");
        let data = file.borrow().get_ref().clone();
        let boxes = top_level(&data);
        // Still the fragmented layout: header moov, padding, two whole fragments.
        assert_eq!(&boxes[..6], ["ftyp", "moov", "free", "moof", "mdat", "moof"], "{boxes:?}");
        assert_eq!(boxes.iter().filter(|b| *b == "moov").count(), 1, "no index may be appended: {boxes:?}");
    }
}
