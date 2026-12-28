//! Cuts a finished MP4 down to a stretch of it without re-encoding. The sample tables are read
//! from the `moov`, the samples in range are copied into a new `moov`-first file, and every other
//! box (codec setup, metadata) is carried over byte for byte, so the picture and sound are exactly
//! the original's.
//!
//! Video can only start on a keyframe, so the start moves back to the keyframe at or before the
//! one asked for: `info` lists them so the player can show where a cut can land. Other tracks
//! start with the sample playing at that moment and get an edit list that lines them up again.
//! Works for any non-fragmented MP4, not only tape's: clips copied over from the NVIDIA app have
//! B-frames (`ctts`) and edit lists of their own, which are taken into account.
//!
//! Chapter marks (Nero `chpl`, what ffmpeg writes and reads for MP4) come along: `info` lists them
//! for the player to show and snap to, and the trimmed file keeps the ones inside the cut.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;

use super::boxes::{bx, full, Put};
use super::chapters;
use super::faststart::{next_box, MAX_MOOV};

/// Slack when comparing times, well under a frame at any rate tape records.
const EPSILON: f64 = 0.001;
/// A trim shorter than this is almost certainly a slip.
pub const MIN_SECONDS: f64 = 0.5;
/// Most samples read from one track, each of which takes some 40 bytes of RAM. Days of video and of
/// AAC; uncompressed audio, where every sample is one of these, gets there in about 7 minutes.
pub(super) const MAX_SAMPLES: usize = 20_000_000;

pub(super) fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

pub(super) fn be32(b: &[u8], at: usize) -> io::Result<u32> {
    b.get(at..at + 4).map(|s| u32::from_be_bytes(s.try_into().unwrap())).ok_or_else(|| invalid("short box"))
}

pub(super) fn be64(b: &[u8], at: usize) -> io::Result<u64> {
    b.get(at..at + 8).map(|s| u64::from_be_bytes(s.try_into().unwrap())).ok_or_else(|| invalid("short box"))
}

/// One box inside a run of boxes: its type, the whole box, and its body.
pub(super) struct Child<'a> {
    pub kind: [u8; 4],
    pub whole: &'a [u8],
    pub body: &'a [u8],
}

pub(super) fn children(data: &[u8]) -> io::Result<Vec<Child<'_>>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 8 <= data.len() {
        let mut size = be32(data, at)? as usize;
        let kind: [u8; 4] = data[at + 4..at + 8].try_into().unwrap();
        let mut header = 8;
        if size == 1 {
            size = be64(data, at + 8)? as usize;
            header = 16;
        } else if size == 0 {
            size = data.len() - at;
        }
        if size < header || at.checked_add(size).is_none_or(|end| end > data.len()) {
            return Err(invalid("damaged box in moov"));
        }
        out.push(Child { kind, whole: &data[at..at + size], body: &data[at + header..at + size] });
        at += size;
    }
    Ok(out)
}

pub(super) fn find<'a, 'b>(list: &'b [Child<'a>], kind: &[u8; 4]) -> Option<&'b Child<'a>> {
    list.iter().find(|c| &c.kind == kind)
}

/// Version byte of a full box, and its body after version and flags.
pub(super) fn full_body<'a>(c: &Child<'a>) -> io::Result<(u8, &'a [u8])> {
    if c.body.len() < 4 {
        return Err(invalid("short box"));
    }
    Ok((c.body[0], &c.body[4..]))
}

#[derive(Clone, Copy)]
pub(super) struct Sample {
    pub offset: u64,
    pub size: u32,
    pub dts: i64,
    pub duration: u32,
    pub cts: i32,
    pub key: bool,
}

pub(super) struct Track {
    pub id: u32,
    pub video: bool,
    pub timescale: u32,
    pub samples: Vec<Sample>,
    pub has_ctts: bool,
    pub ctts_version: u8,
    pub has_stss: bool,
    /// Movie-timescale silence before the media starts, from empty edits.
    pub empty: u64,
    /// Media time shown at the start of the (first non-empty) edit.
    pub media_time: i64,
    /// Movie ticks that edit shows before the track ends. None when nothing cuts the media short.
    pub shown: Option<u64>,
}

impl Track {
    /// Composition offsets are unsigned in version 0 and signed in version 1.
    pub(super) fn offset(&self, s: &Sample) -> i64 {
        if self.ctts_version == 0 { s.cts as u32 as i64 } else { s.cts as i64 }
    }

    fn seconds(&self, s: &Sample, movie_timescale: u32) -> f64 {
        let ticks = s.dts as i128 + self.offset(s) as i128 - self.media_time as i128;
        self.empty as f64 / movie_timescale as f64 + ticks as f64 / self.timescale as f64
    }

    /// Seconds at which the edit list stops showing the track, infinity if it doesn't.
    fn stop(&self, movie_timescale: u32) -> f64 {
        self.shown.map_or(f64::INFINITY, |shown| self.empty.saturating_add(shown) as f64 / movie_timescale as f64)
    }

    /// `end`, where a sample stops showing, or where the edit list stops it if that's earlier.
    /// Edits are measured in whole movie ticks, so one that ends within a tick of the sample was
    /// only rounded and cuts nothing.
    fn held(&self, end: f64, movie_timescale: u32) -> f64 {
        let stop = self.stop(movie_timescale);
        if end > stop + 1.0 / movie_timescale as f64 { stop } else { end }
    }
}

/// The sample tables borrow their entries from the original index. Even a multi-hour recording
/// usually has only a few timing runs, and looking up its frame rate needs no samples at all.
struct Index {
    ftyp: Vec<u8>,
    moov: Vec<u8>,
    file_len: u64,
}

struct Movie<'a> {
    /// QuickTime text tracks referenced by tref/chap. Trimming keeps chpl instead.
    chapter_tracks: Vec<u32>,
    timescale: u32,
    tracks: Vec<IndexedTrack<'a>>,
    video: usize,
}

struct IndexedTrack<'a> {
    track: Track,
    table: SampleTable<'a>,
}

type Word = [u8; 4];

/// A count followed by entries of N big-endian words. Check the count against the box before
/// using it, even for tables a particular operation doesn't need to walk.
fn entries<const N: usize>(b: &[u8]) -> io::Result<&[[Word; N]]> {
    let n = be32(b, 0)? as usize;
    b[4..].as_chunks::<4>().0.as_chunks::<N>().0.get(..n).ok_or_else(|| invalid("short sample table"))
}

struct SampleTable<'a> {
    count: usize,
    fixed: u32,
    sizes: &'a [Word],
    timing: &'a [[Word; 2]],
    composition: &'a [[Word; 2]],
    sync: Option<Vec<u32>>,
    chunk_runs: &'a [[Word; 3]],
    offsets: &'a [u8],
    width: usize,
}

/// A stretch where both the decode duration and the composition offset are constant.
struct TimeRun {
    first: usize,
    end: usize,
    dts: i64,
    delta: u32,
    cts: i32,
}

impl TimeRun {
    fn sample(&self, i: usize) -> Sample {
        let dts = self.dts + (i - self.first) as i64 * self.delta as i64;
        Sample { offset: 0, size: 0, dts, duration: self.delta, cts: self.cts, key: false }
    }
}

impl SampleTable<'_> {
    /// Merge stts and ctts at their run boundaries. Missing composition offsets are zero.
    fn timeline(&self) -> impl Iterator<Item = TimeRun> + '_ {
        let mut timing = self.timing.iter();
        let mut composition = self.composition.iter();
        let (mut first, mut dts) = (0, 0);
        let (mut decode_end, mut delta) = (0, 0);
        let (mut composition_end, mut cts) = (0, 0);
        std::iter::from_fn(move || {
            if first == self.count {
                return None;
            }
            while decode_end == first {
                let &[n, d] = timing.next()?;
                decode_end += u32::from_be_bytes(n) as usize;
                delta = u32::from_be_bytes(d);
            }
            while composition_end == first {
                if let Some(&[n, offset]) = composition.next() {
                    composition_end += (u32::from_be_bytes(n) as usize).min(self.count - first);
                    cts = i32::from_be_bytes(offset);
                } else {
                    composition_end = self.count;
                    cts = 0;
                }
            }
            let end = decode_end.min(composition_end);
            let run = TimeRun { first, end, dts, delta, cts };
            dts += (end - first) as i64 * delta as i64;
            first = end;
            Some(run)
        })
    }

    fn size(&self, i: usize) -> u32 {
        if self.fixed == 0 { u32::from_be_bytes(self.sizes[i]) } else { self.fixed }
    }

    fn bytes(&self, from: usize, to: usize) -> u64 {
        if self.fixed != 0 {
            (to - from) as u64 * self.fixed as u64
        } else {
            self.sizes[from..to].iter().map(|&s| u32::from_be_bytes(s) as u64).sum()
        }
    }

    /// Each chunk's sample range and byte offset, in decode order.
    fn chunks(&self) -> impl Iterator<Item = (usize, usize, u64)> + '_ {
        let mut runs = self.chunk_runs.iter().peekable();
        let (mut first, mut per) = (0, 0);
        self.offsets.chunks_exact(self.width).enumerate().map(move |(i, bytes)| {
            if let Some(&[_, n, _]) = runs.next_if(|r| u32::from_be_bytes(r[0]) as usize == i + 1) {
                per = u32::from_be_bytes(n) as usize;
            }
            let at = if self.width == 8 {
                u64::from_be_bytes(bytes.try_into().unwrap())
            } else {
                u32::from_be_bytes(bytes.try_into().unwrap()) as u64
            };
            let start = first;
            first += per.min(self.count - first);
            (start, first, at)
        })
    }

    /// Expand only the part of a track we are actually going to copy.
    fn samples(&self, from: usize, to: usize) -> Vec<Sample> {
        let mut samples = Vec::with_capacity(to - from);
        for run in self.timeline().take_while(|r| r.first < to) {
            for i in run.first.max(from)..run.end.min(to) {
                let mut s = run.sample(i);
                s.size = self.size(i);
                s.key = self.sync.is_none();
                samples.push(s);
            }
        }
        if let Some(sync) = &self.sync {
            for &i in &sync[sync.partition_point(|&i| (i as usize) < from)..] {
                if i as usize >= to {
                    break;
                }
                samples[i as usize - from].key = true;
            }
        }
        for (a, b, base) in self.chunks().take_while(|&(a, _, _)| a < to) {
            if b <= from {
                continue;
            }
            let start = a.max(from);
            let mut at = base + self.bytes(a, start);
            for s in &mut samples[start - from..b.min(to) - from] {
                s.offset = at;
                at += s.size as u64;
            }
        }
        samples
    }
}

fn read_sample_table<'a>(stbl: &[Child<'a>], file_len: u64) -> io::Result<SampleTable<'a>> {
    let need = |k: &[u8; 4]| find(stbl, k).ok_or_else(|| invalid("incomplete sample table"));
    let (_, stsz) = full_body(find(stbl, b"stsz").ok_or_else(|| invalid("unsupported sample size table"))?)?;
    let fixed = be32(stsz, 0)?;
    let count = be32(stsz, 4)? as usize;
    if count > MAX_SAMPLES {
        return Err(invalid("too many samples in one track"));
    }
    let sizes = if fixed == 0 {
        stsz[8..].as_chunks::<4>().0.get(..count).ok_or_else(|| invalid("short size table"))?
    } else {
        if count as u64 * fixed as u64 > file_len {
            return Err(invalid("sample table larger than the file"));
        }
        &[][..]
    };
    let timing = entries::<2>(full_body(need(b"stts")?)?.1)?;
    if timing.iter().map(|r| u32::from_be_bytes(r[0]) as u64).sum::<u64>() != count as u64 {
        return Err(invalid("sample tables disagree"));
    }
    let composition = match find(stbl, b"ctts") {
        Some(c) => entries::<2>(full_body(c)?.1)?,
        None => &[],
    };
    let sync = match find(stbl, b"stss") {
        Some(c) => {
            // Preserve the old reader's treatment of duplicates, unordered and out-of-range entries.
            let mut keys: Vec<_> = entries::<1>(full_body(c)?.1)?.iter()
                .map(|r| u32::from_be_bytes(r[0]).wrapping_sub(1)).filter(|&i| (i as usize) < count).collect();
            if !keys.is_sorted() {
                keys.sort_unstable();
            }
            keys.dedup();
            Some(keys)
        }
        None => None,
    };
    let (offsets, width) = if let Some(c) = find(stbl, b"co64") {
        (full_body(c)?.1, 8)
    } else {
        (full_body(need(b"stco")?)?.1, 4)
    };
    let n = be32(offsets, 0)? as usize;
    let offsets = offsets[4..].get(..n.checked_mul(width).ok_or_else(|| invalid("bad chunk count"))?).ok_or_else(|| invalid("short offset table"))?;
    let chunk_runs = entries::<3>(full_body(need(b"stsc")?)?.1)?;
    if (n != 0 && chunk_runs.first().is_none_or(|r| u32::from_be_bytes(r[0]) != 1)) || chunk_runs.windows(2).any(|w| w[1][0] <= w[0][0]) {
        return Err(invalid("bad chunk table"));
    }
    let table = SampleTable { count, fixed, sizes, timing, composition, sync, chunk_runs, offsets, width };
    let mut placed = 0;
    for (a, b, at) in table.chunks() {
        if a == count {
            break;
        }
        if at.checked_add(table.bytes(a, b)).is_none_or(|end| end > file_len) {
            return Err(invalid("chunk points outside the file"));
        }
        placed = b;
    }
    if placed != count {
        return Err(invalid("chunk table doesn't cover every sample"));
    }
    Ok(table)
}

impl IndexedTrack<'_> {
    /// Keyframes in decode order, and the furthest presentation end. Within a run all frames
    /// have the same duration and offset, so only its last frame can extend the duration.
    fn keyframes(&self, ts: u32, mut visit: impl FnMut(usize, f64)) -> f64 {
        let mut last: f64 = 0.0;
        let mut next = 0;
        for run in self.table.timeline() {
            let seconds = |i| self.track.seconds(&run.sample(i), ts);
            if let Some(keys) = &self.table.sync {
                while let Some(&i) = keys.get(next) {
                    if i as usize >= run.end {
                        break;
                    }
                    visit(i as usize, seconds(i as usize));
                    next += 1;
                }
            } else {
                for i in run.first..run.end {
                    visit(i, seconds(i));
                }
            }
            last = last.max(seconds(run.end - 1) + run.delta as f64 / self.track.timescale as f64);
        }
        self.track.held(last, ts)
    }

    /// Last sample in decode order satisfying a presentation-time cutoff. B-frames can move
    /// backwards between runs, so a binary search is valid only within a run.
    fn last_matching(&self, ts: u32, before: impl Fn(f64) -> bool) -> Option<usize> {
        let mut last = None;
        for run in self.table.timeline() {
            let matches = |i| before(self.track.seconds(&run.sample(i), ts));
            if matches(run.end - 1) {
                last = Some(run.end - 1);
            } else if run.end > run.first + 1 && matches(run.first) {
                let (mut lo, mut hi) = (run.first, run.end - 1);
                while hi - lo > 1 {
                    let mid = lo + (hi - lo) / 2;
                    if matches(mid) { lo = mid } else { hi = mid }
                }
                last = Some(lo);
            }
        }
        last
    }
}

/// (silence before the media in movie ticks, media time where it starts, movie ticks it's shown for
/// if the edit list ends it there). Only the first stretch of media is followed: with more after it
/// the end isn't known, and neither is it for a length of 0, which some muxers write for "all".
fn read_edits(trak: &[Child]) -> io::Result<(u64, i64, Option<u64>)> {
    let Some(edts) = find(trak, b"edts") else { return Ok((0, 0, None)) };
    let inner = children(edts.body)?;
    let Some(elst) = find(&inner, b"elst") else { return Ok((0, 0, None)) };
    let (version, b) = full_body(elst)?;
    let mut empty = 0u64;
    let mut media: Option<(i64, u64)> = None;
    for i in 0..be32(b, 0)? as usize {
        let (duration, media_time) = if version == 1 {
            (be64(b, 4 + i * 20)?, be64(b, 12 + i * 20)? as i64)
        } else {
            (be32(b, 4 + i * 12)? as u64, be32(b, 8 + i * 12)? as i32 as i64)
        };
        match media {
            None if media_time == -1 => empty = empty.saturating_add(duration),
            None => media = Some((media_time, duration)),
            Some(_) if media_time == -1 => {}
            Some((first, _)) => return Ok((empty, first, None)),
        }
    }
    let (media_time, duration) = media.unwrap_or((0, 0));
    Ok((empty, media_time, (duration > 0).then_some(duration)))
}

fn read_track<'a>(trak: &Child<'a>, file_len: u64) -> io::Result<IndexedTrack<'a>> {
    let kids = children(trak.body)?;
    let mdia = children(find(&kids, b"mdia").ok_or_else(|| invalid("track without media"))?.body)?;
    let (version, mdhd) = full_body(find(&mdia, b"mdhd").ok_or_else(|| invalid("no mdhd"))?)?;
    let timescale = be32(mdhd, if version == 1 { 16 } else { 8 })?;
    // Only needed to recognise a chapter track, so a track without one still reads.
    let id = match find(&kids, b"tkhd") {
        Some(c) => full_body(c).and_then(|(version, b)| be32(b, if version == 1 { 16 } else { 8 })).unwrap_or(0),
        None => 0,
    };
    let (_, hdlr) = full_body(find(&mdia, b"hdlr").ok_or_else(|| invalid("no hdlr"))?)?;
    let video = hdlr.get(4..8) == Some(b"vide");
    let minf = children(find(&mdia, b"minf").ok_or_else(|| invalid("no minf"))?.body)?;
    let stbl = children(find(&minf, b"stbl").ok_or_else(|| invalid("no stbl"))?.body)?;
    find(&stbl, b"stsd").ok_or_else(|| invalid("no stsd"))?;
    let table = read_sample_table(&stbl, file_len)?;
    let ctts = find(&stbl, b"ctts");
    let has_ctts = ctts.is_some();
    let ctts_version = ctts.map_or(0, |c| c.body[0]);
    if ctts_version > 1 {
        return Err(invalid("unsupported composition offset version"));
    }
    let has_stss = table.sync.is_some();
    let (empty, media_time, shown) = read_edits(&kids)?;
    if timescale == 0 {
        return Err(invalid("track has no timescale"));
    }
    let track = Track { id, video, timescale, samples: Vec::new(), has_ctts, ctts_version, has_stss, empty, media_time, shown };
    Ok(IndexedTrack { track, table })
}

/// The movie body, file type box (including its header), and file length. Reject a
/// fragmented recording on its first moof rather than seeking through the entire recording.
fn locate_index(file: &mut File) -> io::Result<(Range<u64>, Option<Range<u64>>, u64)> {
    let file_len = file.metadata()?.len();
    let mut rest = 0..file_len;
    let (mut moov, mut ftyp) = (None, None);
    let mut start = 0;
    while let Some((kind, body)) = next_box(file, &mut rest)? {
        match &kind {
            b"moof" => return Err(invalid("this file was never finished, so it can't be trimmed")),
            b"moov" | b"ftyp" if body.end - start > MAX_MOOV => return Err(invalid("index too large")),
            b"moov" if moov.is_some() => return Err(invalid("multiple movie indexes")),
            b"moov" => moov = Some(body),
            b"ftyp" if ftyp.is_none() => ftyp = Some(start..body.end),
            _ => {}
        }
        start = rest.start;
    }
    Ok((moov.ok_or_else(|| invalid("no index (moov)"))?, ftyp, file_len))
}

fn read_index(file: &mut File) -> io::Result<Index> {
    let (body, ftyp, file_len) = locate_index(file)?;
    // Normalize a final zero-size moov or an extended header for the in-memory box readers.
    let len = (body.end - body.start + 8) as u32;
    let mut moov = vec![0; len as usize];
    moov[..4].copy_from_slice(&len.to_be_bytes());
    moov[4..8].copy_from_slice(b"moov");
    file.seek(SeekFrom::Start(body.start))?;
    file.read_exact(&mut moov[8..])?;
    let mut prefix = Vec::new();
    if let Some(range) = ftyp {
        prefix.resize((range.end - range.start) as usize, 0);
        file.seek(SeekFrom::Start(range.start))?;
        file.read_exact(&mut prefix)?;
    }
    Ok(Index { ftyp: prefix, moov, file_len })
}

fn read_movie(index: &Index) -> io::Result<Movie<'_>> {
    let kids = children(&index.moov[8..])?;
    if find(&kids, b"mvex").is_some() {
        return Err(invalid("this file was never finished, so it can't be trimmed"));
    }
    let (version, mvhd) = full_body(find(&kids, b"mvhd").ok_or_else(|| invalid("no mvhd"))?)?;
    let timescale = be32(mvhd, if version == 1 { 16 } else { 8 })?;
    let tracks = kids.iter().filter(|c| &c.kind == b"trak").map(|t| read_track(t, index.file_len)).collect::<io::Result<Vec<_>>>()?;
    if timescale == 0 {
        return Err(invalid("movie has no timescale"));
    }
    let mut chapter_tracks = Vec::new();
    for trak in kids.iter().filter(|c| &c.kind == b"trak") {
        let inner = children(trak.body)?;
        let Some(tref) = find(&inner, b"tref") else { continue };
        for chap in children(tref.body)?.iter().filter(|c| &c.kind == b"chap") {
            chapter_tracks.extend(chap.body.as_chunks::<4>().0.iter().map(|id| u32::from_be_bytes(*id)));
        }
    }
    let video = tracks.iter().position(|t| t.track.video && t.table.count > 0).ok_or_else(|| invalid("no video in this file"))?;
    Ok(Movie { chapter_tracks, timescale, tracks, video })
}

/// Read just enough of a full box for a metadata field. Never cross into its sibling.
fn prefix<const N: usize>(file: &mut File, body: &Range<u64>) -> Option<[u8; N]> {
    if body.end - body.start < N as u64 {
        return None;
    }
    let mut bytes = [0; N];
    file.seek(SeekFrom::Start(body.start)).ok()?;
    file.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

fn header_timescale(file: &mut File, body: &Range<u64>) -> Option<u32> {
    let bytes = prefix::<24>(file, body)?;
    let at = match bytes[0] { 0 => 12, 1 => 20, _ => return None };
    be32(&bytes, at).ok().filter(|&t| t != 0)
}

fn child_body(file: &mut File, mut parent: Range<u64>, wanted: &[u8; 4]) -> Option<Range<u64>> {
    while let Some((kind, body)) = next_box(file, &mut parent).ok()? {
        if &kind == wanted {
            return Some(body);
        }
    }
    None
}

/// The share encoder needs the capture clock even for long recordings. Only inspect box
/// headers, the media clock, handler and sample count. The trim reader validates the actual
/// sample locations before any of them are copied.
fn video_clock(file: &mut File, trak: Range<u64>, len: u64) -> Option<u32> {
    let mdia = child_body(file, trak, b"mdia")?;
    let handler = child_body(file, mdia.clone(), b"hdlr")?;
    if &prefix::<12>(file, &handler)?[8..] != b"vide" {
        return None;
    }
    let mdhd = child_body(file, mdia.clone(), b"mdhd")?;
    let minf = child_body(file, mdia, b"minf")?;
    let mut stbl = child_body(file, minf, b"stbl")?;
    let (mut description, mut timing, mut sizes, mut chunks, mut offsets) = (false, false, false, false, false);
    while let Some((kind, body)) = next_box(file, &mut stbl).ok()? {
        let table_fits = |file: &mut File, width: u64| -> Option<bool> {
            let n = be32(&prefix::<8>(file, &body)?, 4).ok()? as u64;
            Some(n > 0 && 8 + n * width <= body.end - body.start)
        };
        match &kind {
            b"stsd" => description = true,
            b"stts" => timing = table_fits(file, 8)?,
            b"stsc" => chunks = table_fits(file, 12)?,
            b"stco" => offsets = table_fits(file, 4)?,
            b"co64" => offsets = table_fits(file, 8)?,
            b"stsz" => {
                let header = prefix::<12>(file, &body)?;
                let fixed = be32(&header, 4).ok()? as u64;
                let count = be32(&header, 8).ok()? as u64;
                sizes = count > 0 && count <= MAX_SAMPLES as u64 && fixed * count <= len
                    && (fixed != 0 || 12 + 4 * count <= body.end - body.start);
            }
            _ => {}
        }
    }
    if !description || !timing || !sizes || !chunks || !offsets {
        return None;
    }
    header_timescale(file, &mdhd)
}

/// Tape writes one video tick per capture interval. A player reporting the
/// average sample rate of a replay can miss short bursts of full-rate motion.
pub fn capture_fps(path: &Path) -> Option<u32> {
    let mut file = File::open(path).ok()?;
    let mut header = [0; 40];
    file.read_exact(&mut header).ok()?;
    let ours = [crate::packet::Codec::H264, crate::packet::Codec::Hevc, crate::packet::Codec::Av1].into_iter().any(|codec| {
        let mut expected = Vec::new();
        super::boxes::ftyp(&mut expected, codec);
        expected == header
    });
    if !ours {
        return None;
    }
    let (mut moov, _, len) = locate_index(&mut file).ok()?;
    let mut fps = None;
    let mut timescale = None;
    while let Some((kind, body)) = next_box(&mut file, &mut moov).ok()? {
        match &kind {
            b"mvex" => return None,
            b"mvhd" => timescale = header_timescale(&mut file, &body),
            b"trak" if fps.is_none() => fps = video_clock(&mut file, body, len),
            _ => {}
        }
    }
    timescale?;
    fps.filter(|f| (15..=360).contains(f))
}

/// What the player needs to place a cut.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Info {
    /// Seconds from the start of playback to the end of the last frame.
    pub duration: f64,
    /// Where each keyframe shows, in seconds. A trim can only start on one of these.
    pub keyframes: Vec<f64>,
    /// Chapter marks inside the video, in seconds.
    pub markers: Vec<f64>,
}

/// The chapters a cut from `begin` to `finish` keeps, moved to its start: one at zero for the
/// chapter already playing at `begin`, then every one that starts inside.
fn chapters_between(chapters: &[(f64, String)], begin: f64, finish: f64) -> Vec<(f64, String)> {
    let playing = chapters.iter().rfind(|c| c.0 <= begin + EPSILON).map(|c| (0.0, c.1.clone()));
    let inside = chapters.iter().filter(|c| c.0 > begin + EPSILON && c.0 < finish - EPSILON).map(|c| (c.0 - begin, c.1.clone()));
    playing.into_iter().chain(inside).collect()
}

pub fn info(path: &Path) -> io::Result<Info> {
    let index = read_index(&mut File::open(path)?)?;
    let movie = read_movie(&index)?;
    let video = &movie.tracks[movie.video];
    let mut keyframes = Vec::with_capacity(video.table.sync.as_ref().map_or(video.table.count, Vec::len));
    let duration = video.keyframes(movie.timescale, |_, t| keyframes.push(t.max(0.0)));
    keyframes.retain(|&t| t <= duration);
    // A chapter at the very start or end marks nothing a cut could use.
    let markers = chapters::from_moov(&index.moov).into_iter().map(|c| c.0).filter(|&t| t > EPSILON && t < duration - EPSILON).collect();
    Ok(Info { duration, keyframes, markers })
}

/// Presentation times around the playhead for the player's frame keys. Give it enough
/// neighbors to step repeatedly without sending the whole recording across IPC. A long
/// stretch of constant frame timing only needs a little arithmetic at the playhead.
pub fn frame_times(path: &Path, at: f64) -> io::Result<Vec<f64>> {
    use std::collections::BTreeSet;

    if !at.is_finite() || at < 0.0 {
        return Err(invalid("invalid playhead time"));
    }
    const KEEP: usize = 64;
    let index = read_index(&mut File::open(path)?)?;
    let movie = read_movie(&index)?;
    let video = &movie.tracks[movie.video];
    let track = &video.track;
    let origin = track.empty as f64 / movie.timescale as f64;
    let stop = track.stop(movie.timescale);
    let seconds = |pts: i64| origin + (pts as i128 - track.media_time as i128) as f64 / track.timescale as f64;
    // Runs are ordered by decode time. B-frames can precede an earlier run on screen.
    let mut before = BTreeSet::new();
    let mut after = BTreeSet::new();
    for run in video.table.timeline() {
        if run.delta == 0 {
            continue;
        }
        let pts = run.dts + track.offset(&run.sample(run.first));
        let step = run.delta as i64;
        let time = |i: usize| (pts + i as i64 * step).max(track.media_time);
        let first = seconds(pts);
        let lower_bound = |t: f64| {
            (((t - first) * track.timescale as f64 / step as f64).ceil() as usize).min(run.end - run.first)
        };
        // Exclude samples outside the movie edit. Allow a microsecond for browser time rounding.
        let end = lower_bound(stop - 1e-6);
        // If an edit begins partway through a held frame, that frame is visible at its start.
        let skip = (track.media_time as i128 - pts as i128).max(0) / step as i128;
        let begin = skip.min(end as i128) as usize;
        let split = if at < origin { begin } else { lower_bound(at + 1e-6).clamp(begin, end) };
        for stamp in (begin..split).rev().map(time) {
            if before.len() == KEEP && stamp <= *before.first().unwrap() {
                break;
            }
            before.insert(stamp);
            if before.len() > KEEP {
                before.pop_first();
            }
        }
        for stamp in (split..end).map(time) {
            if after.len() == KEEP && stamp >= *after.last().unwrap() {
                break;
            }
            after.insert(stamp);
            if after.len() > KEEP {
                after.pop_last();
            }
        }
    }
    Ok(before.into_iter().chain(after).map(seconds).collect())
}

/// Which samples of a track the trimmed file keeps.
pub(super) struct Cut<'a> {
    pub track: &'a Track,
    /// Original index of the box, so the right `trak` gets the right tables.
    pub index: usize,
    pub samples: &'a [Sample],
    /// New edit list: silence first (movie ticks), then media from this media time.
    pub empty: u64,
    pub media_time: i64,
    /// Movie ticks this track lasts in the trimmed file; nothing in it shows after this.
    pub limit: u64,
    /// File offsets of this track's chunks in the new file, with the number of samples in each.
    pub chunks: Vec<(u64, u32)>,
}

impl Cut<'_> {
    fn media_ticks(&self) -> u64 {
        let last = self.samples.last().unwrap();
        (last.dts - self.samples[0].dts) as u64 + last.duration as u64
    }

    /// Media ticks from the start of the edit to the end of the last sample shown, which with
    /// B-frames isn't the last one decoded.
    fn shown_ticks(&self) -> u64 {
        let base = self.samples[0].dts;
        let end = if self.track.has_ctts {
            self.samples.iter().map(|s| s.dts - base + self.track.offset(s) + s.duration as i64).max().unwrap_or(0)
        } else {
            self.media_ticks() as i64
        };
        end.saturating_sub(self.media_time).max(0) as u64
    }

    /// Movie ticks from the start until this track ends.
    fn presented(&self, movie_timescale: u32) -> u64 {
        let media = self.shown_ticks() as u128 * movie_timescale as u128 / self.track.timescale as u128;
        (self.empty as u128 + media).min(self.limit as u128) as u64
    }
}

/// The moment `start` would actually begin at: the keyframe at or before it.
pub fn snap(info: &Info, start: f64) -> f64 {
    info.keyframes.iter().copied().filter(|&k| k <= start + EPSILON).fold(info.keyframes.first().copied().unwrap_or(0.0), f64::max)
}

/// Writes `from` between `start` and `end` seconds to `to` (replacing it if it exists) and returns
/// where the copy really starts and ends in the original's time.
pub fn trim(from: &Path, to: &Path, start: f64, end: f64) -> io::Result<(f64, f64)> {
    trim_to(from, to, start, end, true)
}

/// Like `trim`, refusing to replace a file created after the gallery chose a name.
pub fn trim_new(from: &Path, to: &Path, start: f64, end: f64) -> io::Result<(f64, f64)> {
    trim_to(from, to, start, end, false)
}

fn trim_to(from: &Path, to: &Path, start: f64, end: f64, replace: bool) -> io::Result<(f64, f64)> {
    if !start.is_finite() || end.is_nan() || end <= start {
        return Err(invalid("nothing between those times"));
    }
    let mut source = File::open(from)?;
    let index = read_index(&mut source)?;
    let mut movie = read_movie(&index)?;
    let ts = movie.timescale;
    let video = &mut movie.tracks[movie.video];

    // The preceding keyframe can be before the start of playback. Keep the hidden frames
    // needed to decode the first visible one, and preserve the original edit at each end.
    let mut first = None;
    video.keyframes(ts, |i, at| {
        if first.is_none() || at <= start + EPSILON {
            first = Some((i, at.max(0.0)));
        }
    });
    let (first, begin) = first.ok_or_else(|| invalid("no keyframes"))?;
    let end = end.min(video.track.stop(ts));
    let last = video.last_matching(ts, |t| t < end - EPSILON).filter(|&l| l >= first);
    let Some(last) = last else { return Err(invalid("nothing between those times")) };
    video.track.samples = video.table.samples(first, last + 1);
    // With B-frames, frames shown after the end can be needed to decode ones before it.
    // Keep them but stop the edit list before they show.
    let video = &video.track;
    let finish = video.samples.iter()
        .map(|s| (video.seconds(s, ts), s.duration))
        .filter(|&(at, _)| at < end - EPSILON)
        .map(|(at, duration)| at + duration as f64 / video.timescale as f64)
        .fold(begin, f64::max);
    let finish = video.held(finish, ts);
    if finish - begin < MIN_SECONDS {
        return Err(invalid("too short to save"));
    }

    let mut cuts = Vec::new();
    for (i, indexed) in movie.tracks.iter_mut().enumerate() {
        if i != movie.video && movie.chapter_tracks.contains(&indexed.track.id) {
            continue;
        }
        let stop = indexed.track.held(finish, ts);
        if i != movie.video {
            // From the sample playing at begin (or the first after it) to the last starting before the end.
            let from = indexed.last_matching(ts, |t| t <= begin + EPSILON).unwrap_or(0);
            let to = indexed.last_matching(ts, |t| t < stop - EPSILON);
            let Some(to) = to.filter(|&to| to >= from && stop > begin + EPSILON) else { continue };
            indexed.track.samples = indexed.table.samples(from, to + 1);
        }
        let track = &indexed.track;
        let first_sample = &track.samples[0];
        let shows = track.seconds(first_sample, ts) - begin;
        // Silence before it if it starts late, or skip into it if it started early.
        let (empty, media_time) = if shows >= 0.0 {
            ((shows * ts as f64).round() as u64, track.offset(first_sample))
        } else {
            (0, track.offset(first_sample).saturating_add((-shows * track.timescale as f64).round() as i64))
        };
        let limit = ((stop - begin) * ts as f64).round() as u64;
        cuts.push(Cut { track, index: i, samples: &track.samples, empty, media_time, limit, chunks: Vec::new() });
    }

    // Interleave each half-second of decode time, skipping empty windows during long holds.
    let mut order: Vec<(usize, usize, usize)> = Vec::new(); // (cut, from, to)
    let mut next = vec![0usize; cuts.len()];
    let window = |c: &Cut, n: usize| (c.samples[n].dts - c.samples[0].dts) * 2 / c.track.timescale as i64;
    let mut payload = 0u64;
    while let Some(slot) = cuts.iter().zip(&next).filter(|(c, n)| **n < c.samples.len()).map(|(c, &n)| window(c, n)).min() {
        for (i, c) in cuts.iter_mut().enumerate() {
            let from = next[i];
            let mut to = from;
            let at = payload;
            while to < c.samples.len() && window(c, to) == slot {
                payload = payload.checked_add(c.samples[to].size as u64).ok_or_else(|| invalid("trim too large"))?;
                to += 1;
            }
            if to > from {
                order.push((i, from, to));
                c.chunks.push((at, (to - from) as u32));
                next[i] = to;
            }
        }
    }
    let ftyp = &index.ftyp;
    let chapters = chapters_between(&chapters::from_moov(&index.moov), begin, finish);
    let moov = super::faststart::front_index(ftyp.len() as u64, payload, |wide| {
        new_moov(&index.moov, ts, &cuts, wide, Some(&chapters))
    })?;

    let (temporary, ()) = super::stage(to, ".trim.tmp", |out| {
        out.write_all(ftyp)?;
        out.write_all(&moov)?;
        out.write_all(&1u32.to_be_bytes())?;
        out.write_all(b"mdat")?;
        out.write_all(&(payload + 16).to_be_bytes())?;
        // Runs of samples that sit together in the source are copied in one go.
        let mut run: Option<(u64, u64)> = None;
        for &(i, from, to) in &order {
            for s in &cuts[i].samples[from..to] {
                run = match run {
                    Some((start, len)) if start + len == s.offset => Some((start, len + s.size as u64)),
                    other => {
                        if let Some((start, len)) = other {
                            copy(&mut source, out, start, len)?;
                        }
                        Some((s.offset, s.size as u64))
                    }
                };
            }
        }
        if let Some((start, len)) = run {
            copy(&mut source, out, start, len)?;
        }
        Ok(())
    })?;
    if replace {
        temporary.persist(to)
    } else {
        temporary.persist_noclobber(to)
    }.map_err(|e| e.error)?;
    Ok((begin, finish))
}

fn copy(from: &mut File, to: &mut impl Write, start: u64, length: u64) -> io::Result<()> {
    from.seek(SeekFrom::Start(start))?;
    if io::copy(&mut from.take(length), to)? != length {
        return Err(invalid("file ended early"));
    }
    Ok(())
}

/// Copy mvhd, tkhd or mdhd, widening its times as well as the duration when a version 0
/// header (in particular the empty header of a crashed recording) can't hold the result.
fn write_duration(out: &mut Vec<u8>, c: &Child, v0_at: usize, value: u64) -> io::Result<()> {
    let (version, body) = full_body(c)?;
    let (at, width) = match version {
        0 => (v0_at, 4),
        1 => (v0_at + 8, 8),
        _ => return Err(invalid("unsupported duration version")),
    };
    if body.len() < at + width {
        return Err(invalid("short duration box"));
    }
    if version == 0 && value > u32::MAX as u64 {
        let flags = be32(c.body, 0)? & 0xff_ffff;
        let created = be32(body, 0)?;
        let modified = be32(body, 4)?;
        full(out, &c.kind, 1, flags, |o| {
            o.u64(created as u64);
            o.u64(modified as u64);
            o.extend_from_slice(&body[8..at]);
            o.u64(value);
            o.extend_from_slice(&body[at + width..]);
        });
    } else {
        let pos = out.len() + c.whole.len() - body.len() + at;
        out.extend_from_slice(c.whole);
        out[pos..pos + width].copy_from_slice(&value.to_be_bytes()[8 - width..]);
    }
    Ok(())
}

/// The original `moov` with new sample tables, durations and edit lists. Tracks left with nothing
/// in range are dropped, and so is `mvex` (only a repaired recording has one); every other box is
/// copied as it was. `chapters`, when given, replace any the original had.
pub(super) fn new_moov(moov: &[u8], ts: u32, cuts: &[Cut], wide: bool, chapters: Option<&[(f64, String)]>) -> io::Result<Vec<u8>> {
    let longest = cuts.iter().map(|c| c.presented(ts)).max().unwrap_or(0);
    let mut out = Vec::new();
    let kids = children(&moov[8..])?;
    let mut track = 0;
    bx(&mut out, b"moov", |o| -> io::Result<()> {
        for c in &kids {
            match &c.kind {
                b"mvhd" => write_duration(o, c, 12, longest)?,
                b"trak" => {
                    if let Some(cut) = cuts.iter().find(|x| x.index == track) {
                        new_trak(o, c, cut, ts, wide, chapters.is_some())?;
                    }
                    track += 1;
                }
                b"mvex" => {}
                b"udta" if chapters.is_some() => {
                    new_udta(o, c, chapters.unwrap_or_default())?;
                }
                _ => o.extend_from_slice(c.whole),
            }
        }
        // A file without user data gets some only to carry chapters.
        if let Some(list) = chapters.filter(|l| !l.is_empty()) {
            if find(&kids, b"udta").is_none() {
                bx(o, b"udta", |o| o.extend_from_slice(&chapters::chpl(list)));
            }
        }
        Ok(())
    })?;
    check_index_size(out.len() as u64)?;
    Ok(out)
}

/// MAX_MOOV bounds allocations from untrusted file headers. A recording's
/// reconstructed tables can legitimately exceed it. Like the recording writer,
/// we emit a normal box with a 32-bit length.
fn check_index_size(bytes: u64) -> io::Result<()> {
    u32::try_from(bytes).map(|_| ()).map_err(|_| invalid("index too large"))
}

fn new_udta(o: &mut Vec<u8>, udta: &Child, chapters: &[(f64, String)]) -> io::Result<()> {
    let kids = children(udta.body)?;
    bx(o, b"udta", |o| {
        for c in kids.iter().filter(|c| &c.kind != b"chpl") {
            o.extend_from_slice(c.whole);
        }
        if !chapters.is_empty() {
            o.extend_from_slice(&chapters::chpl(chapters));
        }
    });
    Ok(())
}

fn new_trak(o: &mut Vec<u8>, trak: &Child, cut: &Cut, movie_timescale: u32, wide: bool, chapters: bool) -> io::Result<()> {
    let kids = children(trak.body)?;
    bx(o, b"trak", |o| {
        for c in &kids {
            match &c.kind {
                b"tkhd" => {
                    write_duration(o, c, 16, cut.presented(movie_timescale))?;
                    edit_list(o, cut, movie_timescale);
                }
                b"edts" => {}
                // Points at a chapter track, which a trim drops.
                b"tref" if chapters => {
                    let inner = children(c.body)?;
                    if inner.iter().any(|r| &r.kind != b"chap") {
                        bx(o, b"tref", |o| inner.iter().filter(|r| &r.kind != b"chap").for_each(|r| o.extend_from_slice(r.whole)));
                    }
                }
                b"mdia" => {
                    new_mdia(o, c, cut, wide)?;
                }
                _ => o.extend_from_slice(c.whole),
            }
        }
        Ok(())
    })
}

fn edit_list(o: &mut Vec<u8>, cut: &Cut, movie_timescale: u32) {
    let media = cut.presented(movie_timescale).saturating_sub(cut.empty);
    let big = cut.empty > u32::MAX as u64 || media > u32::MAX as u64 || cut.media_time > i32::MAX as i64;
    bx(o, b"edts", |o| {
        full(o, b"elst", big as u8, 0, |o| {
            let entry = |o: &mut Vec<u8>, duration: u64, media_time: i64| {
                if big {
                    o.u64(duration);
                    o.u64(media_time as u64);
                } else {
                    o.u32(duration as u32);
                    o.u32(media_time as i32 as u32);
                }
                o.u32(0x0001_0000);
            };
            o.u32(if cut.empty > 0 { 2 } else { 1 });
            if cut.empty > 0 {
                entry(o, cut.empty, -1);
            }
            entry(o, media, cut.media_time);
        });
    });
}

fn new_mdia(o: &mut Vec<u8>, mdia: &Child, cut: &Cut, wide: bool) -> io::Result<()> {
    let kids = children(mdia.body)?;
    bx(o, b"mdia", |o| {
        for c in &kids {
            match &c.kind {
                b"mdhd" => write_duration(o, c, 12, cut.media_ticks())?,
                b"minf" => {
                    new_minf(o, c, cut, wide)?;
                }
                _ => o.extend_from_slice(c.whole),
            }
        }
        Ok(())
    })
}

fn new_minf(o: &mut Vec<u8>, minf: &Child, cut: &Cut, wide: bool) -> io::Result<()> {
    let kids = children(minf.body)?;
    let stbl = find(&kids, b"stbl").ok_or_else(|| invalid("no stbl"))?;
    let stsd = find(&children(stbl.body)?, b"stsd").ok_or_else(|| invalid("no stsd"))?.whole;
    bx(o, b"minf", |o| {
        for c in &kids {
            if &c.kind == b"stbl" {
                new_stbl(o, stsd, cut, wide);
            } else {
                o.extend_from_slice(c.whole);
            }
        }
    });
    Ok(())
}

/// Runs of equal values, as (count, value).
fn runs<T: PartialEq + Copy>(values: impl Iterator<Item = T>) -> Vec<(u32, T)> {
    let mut out: Vec<(u32, T)> = Vec::new();
    for v in values {
        match out.last_mut() {
            Some((n, last)) if *last == v => *n += 1,
            _ => out.push((1, v)),
        }
    }
    out
}

fn new_stbl(o: &mut Vec<u8>, stsd: &[u8], cut: &Cut, wide: bool) {
    let samples = cut.samples;
    bx(o, b"stbl", |o| {
        o.extend_from_slice(stsd);
        let stts = runs(samples.iter().map(|s| s.duration));
        full(o, b"stts", 0, 0, |o| {
            o.u32(stts.len() as u32);
            for (count, delta) in stts {
                o.u32(count);
                o.u32(delta);
            }
        });
        if cut.track.has_ctts {
            let ctts = runs(samples.iter().map(|s| s.cts));
            full(o, b"ctts", cut.track.ctts_version, 0, |o| {
                o.u32(ctts.len() as u32);
                for (count, offset) in ctts {
                    o.u32(count);
                    o.u32(offset as u32);
                }
            });
        }
        if cut.track.has_stss {
            let keys: Vec<u32> = samples.iter().enumerate().filter(|(_, s)| s.key).map(|(i, _)| i as u32 + 1).collect();
            full(o, b"stss", 0, 0, |o| {
                o.u32(keys.len() as u32);
                for k in keys {
                    o.u32(k);
                }
            });
        }
        full(o, b"stsc", 0, 0, |o| {
            let mut list: Vec<(u32, u32)> = Vec::new();
            for (i, &(_, n)) in cut.chunks.iter().enumerate() {
                if list.last().map(|r| r.1) != Some(n) {
                    list.push((i as u32 + 1, n));
                }
            }
            o.u32(list.len() as u32);
            for (first, n) in list {
                o.u32(first);
                o.u32(n);
                o.u32(1);
            }
        });
        full(o, b"stsz", 0, 0, |o| {
            o.u32(0);
            o.u32(samples.len() as u32);
            for s in samples {
                o.u32(s.size);
            }
        });
        if wide {
            full(o, b"co64", 0, 0, |o| {
                o.u32(cut.chunks.len() as u32);
                for c in &cut.chunks {
                    o.u64(c.0);
                }
            });
        } else {
            full(o, b"stco", 0, 0, |o| {
                o.u32(cut.chunks.len() as u32);
                for c in &cut.chunks {
                    o.u32(c.0 as u32);
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snaps_back_to_the_keyframe_before() {
        let info = Info { duration: 10.0, keyframes: vec![0.0, 2.0, 4.0, 6.0], markers: vec![] };
        assert_eq!(snap(&info, 3.9), 2.0);
        assert_eq!(snap(&info, 4.0), 4.0);
        assert_eq!(snap(&info, 0.0), 0.0);
        assert_eq!(snap(&info, 9.0), 6.0);
    }

    use super::super::boxes::{bx, full, Put};

    /// A one-track file with 10 one-byte samples in one chunk, and `tables` as its sample tables
    /// after stsd (stts, stsz and any others; stsc and stco come after them).
    fn crafted(name: &str, tables: impl FnOnce(&mut Vec<u8>)) -> std::path::PathBuf {
        crafted_with(name, &[], tables)
    }

    /// `crafted` with an edit list of (movie ticks at 1000 a second, media time at 10 a second).
    fn crafted_with(name: &str, edits: &[(u32, i32)], tables: impl FnOnce(&mut Vec<u8>)) -> std::path::PathBuf {
        let mut file = Vec::new();
        bx(&mut file, b"ftyp", |o| o.extend_from_slice(b"isom\0\0\0\0"));
        let data_at = file.len() as u32 + 8;
        bx(&mut file, b"mdat", |o| o.zeros(10));
        bx(&mut file, b"moov", |o| {
            full(o, b"mvhd", 0, 0, |o| {
                o.zeros(8);
                o.u32(1000);
                o.zeros(84);
            });
            bx(o, b"trak", |o| {
                full(o, b"tkhd", 0, 3, |o| {
                    o.zeros(8);
                    o.u32(1);
                    o.zeros(68);
                });
                if !edits.is_empty() {
                    bx(o, b"edts", |o| elst(o, edits));
                }
                bx(o, b"mdia", |o| {
                    full(o, b"mdhd", 0, 0, |o| {
                        o.zeros(8);
                        o.u32(10);
                        o.zeros(8);
                    });
                    full(o, b"hdlr", 0, 0, |o| {
                        o.u32(0);
                        o.extend_from_slice(b"vide");
                        o.zeros(13);
                    });
                    bx(o, b"minf", |o| {
                        bx(o, b"stbl", |o| {
                            full(o, b"stsd", 0, 0, |o| o.u32(0));
                            tables(o);
                            full(o, b"stsc", 0, 0, |o| {
                                o.u32(1);
                                o.u32(1);
                                o.u32(10);
                                o.u32(1);
                            });
                            full(o, b"stco", 0, 0, |o| {
                                o.u32(1);
                                o.u32(data_at);
                            });
                        });
                    });
                });
            });
        });
        let dir = std::env::temp_dir().join(format!("tape-trim-crafted-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, file).unwrap();
        path
    }

    fn elst(o: &mut Vec<u8>, edits: &[(u32, i32)]) {
        full(o, b"elst", 0, 0, |o| {
            o.u32(edits.len() as u32);
            for &(duration, media_time) in edits {
                o.u32(duration);
                o.u32(media_time as u32);
                o.u32(0x0001_0000);
            }
        });
    }

    /// Ten samples with only the first a keyframe.
    fn one_keyframe(o: &mut Vec<u8>) {
        stts(o, 10);
        stsz(o, 1, 10);
        full(o, b"stss", 0, 0, |o| {
            o.u32(1);
            o.u32(1);
        });
    }

    #[test]
    fn what_the_edit_list_hides_stays_hidden() {
        // Plays 0.3-0.9 s of one second of video, so the only keyframe is before the start and the
        // last frame after the end.
        let path = crafted_with("hidden.mp4", &[(600, 3)], one_keyframe);
        let before = info(&path).unwrap();
        assert_eq!(before.keyframes, [0.0]);
        assert!((before.duration - 0.6).abs() < 1e-9, "{}", before.duration);
        let out = path.with_file_name("hidden-out.mp4");
        let (begin, end) = trim(&path, &out, 0.0, 10.0).unwrap();
        assert_eq!(begin, 0.0);
        assert!((end - 0.6).abs() < 1e-9, "{end}");
        let after = info(&out).unwrap();
        assert_eq!(after.keyframes, [0.0]);
        assert!((after.duration - 0.6).abs() < 1e-9, "{}", after.duration);
        let index = read_index(&mut File::open(&out).unwrap()).unwrap();
        let movie = read_movie(&index).unwrap();
        // The keyframe and the hidden frames after it are still needed to decode the rest.
        assert_eq!((movie.tracks[0].table.count, movie.tracks[0].track.media_time, movie.tracks[0].track.shown), (9, 3, Some(600)));
        // Trimming the copy again changes nothing.
        let again = path.with_file_name("hidden-again.mp4");
        trim(&out, &again, 0.0, 10.0).unwrap();
        assert_eq!(std::fs::read(&again).unwrap(), std::fs::read(&out).unwrap());
    }

    #[test]
    fn an_edit_rounded_to_a_tick_cuts_nothing() {
        let path = crafted_with("rounded.mp4", &[(999, 0)], one_keyframe);
        assert!((info(&path).unwrap().duration - 1.0).abs() < 1e-9);
    }

    #[test]
    fn edit_lists_end_the_media_only_when_they_say_so() {
        let edits = |list: &[(u32, i32)]| {
            let mut trak = Vec::new();
            bx(&mut trak, b"edts", |o| elst(o, list));
            read_edits(&children(&trak).unwrap()).unwrap()
        };
        assert_eq!(edits(&[(500, -1), (2000, 7)]), (500, 7, Some(2000)));
        assert_eq!(edits(&[(0, 7)]), (0, 7, None));
        assert_eq!(edits(&[(500, -1)]), (500, 0, None));
        // More media after the first stretch.
        assert_eq!(edits(&[(2000, 7), (100, -1), (2000, 90)]), (0, 7, None));
        assert_eq!(edits(&[(2000, 7), (100, -1)]), (0, 7, Some(2000)));
    }

    /// Where each of 10 one-byte samples is put by `stsc` runs of (first chunk, samples per chunk),
    /// with four chunks 100 bytes apart.
    fn placed(runs: &[(u32, u32)]) -> io::Result<Vec<u64>> {
        let mut stbl = Vec::new();
        stts(&mut stbl, 10);
        stsz(&mut stbl, 1, 10);
        full(&mut stbl, b"stsc", 0, 0, |o| {
            o.u32(runs.len() as u32);
            for &(first, per) in runs {
                o.u32(first);
                o.u32(per);
                o.u32(1);
            }
        });
        full(&mut stbl, b"stco", 0, 0, |o| {
            o.u32(4);
            (0..4).for_each(|n| o.u32(n * 100));
        });
        let table = read_sample_table(&children(&stbl)?, 1000)?;
        Ok(table.samples(0, table.count).iter().map(|s| s.offset).collect())
    }

    #[test]
    fn chunk_runs_place_every_sample() {
        assert_eq!(placed(&[(1, 1), (3, 4)]).unwrap(), [0, 100, 200, 201, 202, 203, 300, 301, 302, 303]);
        assert_eq!(placed(&[(1, 1), (2, 2), (3, 3), (4, 4)]).unwrap(), [0, 100, 101, 200, 201, 202, 300, 301, 302, 303]);
        // A run past the last chunk is never reached.
        assert_eq!(placed(&[(1, 3), (9, 1)]).unwrap().len(), 10);
        for bad in [&[(2, 5)][..], &[(1, 4), (1, 4)], &[(1, 4), (3, 4), (2, 4)], &[]] {
            assert!(placed(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn too_many_samples_are_refused_before_they_take_memory() {
        let path = crafted("many.mp4", |o| {
            stts(o, 10);
            stsz(o, 1, MAX_SAMPLES as u32 + 1);
        });
        assert!(info(&path).unwrap_err().to_string().contains("too many samples"));
    }

    #[test]
    fn a_copy_that_cant_be_put_in_place_is_cleaned_up() {
        let path = crafted("in-place.mp4", |o| {
            stts(o, 10);
            stsz(o, 1, 10);
        });
        // A folder with something in it can't be replaced by a file.
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("taken.mp4");
        std::fs::create_dir_all(to.join("inside")).unwrap();
        assert!(trim(&path, &to, 0.0, 1.0).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    fn stts(o: &mut Vec<u8>, count: u32) {
        full(o, b"stts", 0, 0, |o| {
            o.u32(1);
            o.u32(count);
            o.u32(1);
        });
    }

    fn stsz(o: &mut Vec<u8>, fixed: u32, count: u32) {
        full(o, b"stsz", 0, 0, |o| {
            o.u32(fixed);
            o.u32(count);
            if fixed == 0 {
                for _ in 0..count {
                    o.u32(1);
                }
            }
        });
    }

    fn time_entries(o: &mut Vec<u8>, kind: &[u8; 4], version: u8, entries: &[(u32, u32)]) {
        full(o, kind, version, 0, |o| {
            o.u32(entries.len() as u32);
            for &(count, value) in entries {
                o.u32(count);
                o.u32(value);
            }
        });
    }

    #[test]
    fn frame_steps_follow_presentation_time_and_skip_hidden_samples() {
        let path = crafted("frame-steps.mp4", |o| {
            stsz(o, 1, 10);
            time_entries(o, b"stts", 0, &[(2, 1), (1, 4), (7, 1)]);
            time_entries(o, b"ctts", 1, &[(1, 0), (1, 2), (1, u32::MAX), (7, 0)]);
        });
        let times = [0.0, 0.1, 0.3, 0.6, 0.7, 0.8, 0.9, 1.0, 1.1, 1.2];
        for at in [0.0, 0.1, 0.48, 0.9, 1.2, 1.3] {
            assert_eq!(frame_times(&path, at).unwrap(), times);
        }
        assert!(frame_times(&path, f64::NAN).is_err());
        let path = crafted_with("frame-edit.mp4", &[(600, 3)], one_keyframe);
        assert_eq!(frame_times(&path, 0.2).unwrap(), [0.0, 0.1, 0.2, 0.3, 0.4, 0.5]);
        let held = crafted_with("frame-hold.mp4", &[(400, 3)], |o| {
            stsz(o, 1, 10);
            time_entries(o, b"stts", 0, &[(1, 4), (9, 1)]);
        });
        assert_eq!(frame_times(&held, 0.2).unwrap(), [0.0, 0.1, 0.2, 0.3]);
    }

    #[test]
    fn variable_durations_and_b_frames_keep_presentation_order_across_runs() {
        let path = crafted("runs.mp4", |o| {
            stsz(o, 0, 10);
            time_entries(o, b"stts", 0, &[(2, 1), (0, 99), (1, 4), (4, 1), (3, 2)]);
            time_entries(o, b"ctts", 1, &[(1, 0), (1, 2), (1, u32::MAX), (0, 123), (4, 0), (1, 7), (2, 0)]);
            full(o, b"stss", 0, 0, |o| {
                o.u32(7);
                for n in [8, 1, 3, 4, 4, 0, 11] {
                    o.u32(n);
                }
            });
        });
        // The eighth frame ends last, but is decoded before two earlier frames. The third
        // frame has a negative composition offset. Keyframe numbers are one-based.
        let before = info(&path).unwrap();
        assert_eq!(before.keyframes, [0.0, 0.1, 0.6, 1.7]);
        assert!((before.duration - 1.9).abs() < 1e-9);
        let out = path.with_file_name("runs-cut.mp4");
        let (begin, finish) = trim(&path, &out, 0.9, 1.55).unwrap();
        assert_eq!(begin, 0.6);
        assert!((finish - 1.6).abs() < 1e-9);
        let after = info(&out).unwrap();
        assert_eq!(after.keyframes, [0.0]);
        assert!((after.duration - 1.0).abs() < 1e-9);
        let index = read_index(&mut File::open(out).unwrap()).unwrap();
        let movie = read_movie(&index).unwrap();
        let table = &movie.tracks[0].table;
        assert_eq!(table.count, 7, "the late reference frame is still needed for decoding");
        assert_eq!(table.samples(0, 7)[4].cts, 7);
    }

    #[test]
    fn version_zero_composition_offsets_are_unsigned() {
        let path = crafted("unsigned.mp4", |o| {
            one_keyframe(o);
            time_entries(o, b"ctts", 0, &[(10, 0x8000_0000)]);
        });
        let start = 0x8000_0000u32 as f64 / 10.0;
        let before = info(&path).unwrap();
        assert_eq!(before.keyframes, [start]);
        let out = path.with_file_name("unsigned-cut.mp4");
        trim(&path, &out, start, start + 1.0).unwrap();
        let after = info(&out).unwrap();
        assert_eq!(after.keyframes, [0.0]);
        assert!((after.duration - 1.0).abs() < 1e-9);
    }

    #[test]
    fn long_holds_skip_empty_windows_and_widen_duration_boxes() {
        let path = crafted("long-hold.mp4", |o| {
            stsz(o, 1, 10);
            time_entries(o, b"stts", 0, &[(1, u32::MAX), (9, 1)]);
        });
        let out = path.with_file_name("long-hold-cut.mp4");
        let total = u32::MAX as u64 + 9;
        trim(&path, &out, 0.0, total as f64 / 10.0).unwrap();
        assert_eq!(info(&out).unwrap(), info(&path).unwrap());
        let index = read_index(&mut File::open(out).unwrap()).unwrap();
        let movie = read_movie(&index).unwrap();
        assert_eq!(movie.tracks[0].table.chunks().count(), 3);
        for (kind, at, expected) in [(b"mvhd", 20, total * 100), (b"tkhd", 24, total * 100), (b"mdhd", 20, total)] {
            let version = index.moov.windows(4).position(|w| w == kind).unwrap() + 4;
            assert_eq!(index.moov[version], 1);
            assert_eq!(be64(&index.moov, version + 4 + at).unwrap(), expected);
        }
    }

    #[test]
    fn truncated_tables_and_offsets_outside_the_file_are_rejected_before_copying() {
        for (i, offset) in [u64::MAX - 2, 1 << 32].into_iter().enumerate() {
            let path = crafted(&format!("outside-{i}.mp4"), |o| {
                one_keyframe(o);
                full(o, b"co64", 0, 0, |o| {
                    o.u32(1);
                    o.u64(offset);
                });
            });
            let out = path.with_file_name(format!("outside-{i}-out.mp4"));
            std::fs::write(&out, b"existing").unwrap();
            assert!(info(&path).is_err());
            assert!(trim(&path, &out, 0.0, 1.0).is_err());
            assert_eq!(std::fs::read(out).unwrap(), b"existing");
        }
        for kind in [b"stts", b"ctts", b"stss", b"stsc", b"co64"] {
            let path = crafted(&format!("short-{}.mp4", String::from_utf8_lossy(kind)), |o| {
                full(o, kind, 0, 0, |o| o.u32(u32::MAX));
                one_keyframe(o);
            });
            assert!(info(&path).is_err(), "{kind:?}");
        }
    }

    #[test]
    fn generated_recording_index_can_exceed_the_input_allocation_limit() {
        let video_sizes = 14 * 3600 * 360 * 4;
        assert!(video_sizes > MAX_MOOV);
        check_index_size(video_sizes).unwrap();
        assert!(check_index_size(u32::MAX as u64 + 1).is_err());
    }

    #[test]
    fn gallery_trim_never_replaces_a_file_that_won_the_name() {
        let path = crafted("late.mp4", one_keyframe);
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("late trim.mp4");
        std::fs::write(&to, b"another movie").unwrap();
        assert_eq!(trim_new(&path, &to, 0.0, 1.0).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(to).unwrap(), b"another movie");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn retry_skips_an_existing_temporary_file() {
        let path = crafted("busy.mp4", one_keyframe);
        let out = path.with_file_name("busy-cut.mp4");
        let other = out.with_extension("trim.tmp");
        std::fs::write(&other, b"another trim").unwrap();
        trim(&path, &out, 0.0, 1.0).unwrap();
        assert_eq!(std::fs::read(other).unwrap(), b"another trim");
        assert_eq!(info(&out).unwrap().keyframes.len(), 1);
    }

    #[test]
    fn a_sound_crafted_file_reads() {
        let path = crafted("sound.mp4", |o| {
            stts(o, 10);
            stsz(o, 1, 10);
        });
        let info = info(&path).unwrap();
        assert_eq!(info.keyframes.len(), 10);
        assert!((info.duration - 1.0).abs() < 1e-9);
    }

    #[test]
    fn a_huge_timing_count_is_refused_without_allocating_it() {
        let path = crafted("stts.mp4", |o| {
            stts(o, u32::MAX);
            stsz(o, 1, 10);
        });
        assert!(info(&path).is_err());
    }

    #[test]
    fn a_fixed_size_table_larger_than_the_file_is_refused() {
        let path = crafted("stsz.mp4", |o| {
            stts(o, 10);
            stsz(o, 1, u32::MAX);
        });
        assert!(info(&path).is_err());
    }

    #[test]
    fn a_huge_offset_table_count_is_capped() {
        let path = crafted("ctts.mp4", |o| {
            stts(o, 10);
            stsz(o, 1, 10);
            full(o, b"ctts", 0, 0, |o| {
                o.u32(1);
                o.u32(u32::MAX);
                o.u32(0);
            });
        });
        assert_eq!(info(&path).unwrap().keyframes.len(), 10);
    }

    #[test]
    fn a_child_box_size_that_wraps_is_refused() {
        let path = crafted("wrap.mp4", |o| {
            stts(o, 10);
            stsz(o, 1, 10);
            o.u32(1);
            o.extend_from_slice(b"junk");
            o.u64(u64::MAX - 3);
        });
        assert!(info(&path).is_err());
    }

    #[test]
    fn chapters_round_trip_and_follow_the_cut() {
        let list = vec![(0.0, "Start".to_string()), (2.5, "Ace".to_string()), (7.25, "é".repeat(200))];
        let mut moov = Vec::new();
        bx(&mut moov, b"moov", |o| o.extend_from_slice(&chapters::udta(&list)));
        let read = chapters::from_moov(&moov);
        assert_eq!(read.len(), 3);
        assert_eq!(read[1], (2.5, "Ace".to_string()));
        assert_eq!(read[2].1, "é".repeat(127), "cut to 255 bytes on a character boundary");
        let kept = chapters_between(&list, 2.0, 7.0);
        assert_eq!(kept, [(0.0, "Start".to_string()), (0.5, "Ace".to_string())]);
        assert!(chapters_between(&[], 1.0, 2.0).is_empty());
    }

    #[test]
    fn runs_group_equal_neighbours() {
        assert_eq!(runs([1, 1, 2, 1].into_iter()), vec![(2, 1), (1, 2), (1, 1)]);
    }
}
