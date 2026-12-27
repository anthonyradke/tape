//! Moves a finished MP4's `moov` in front of its `mdat`, so a player can start before it has the
//! whole file: what ffmpeg's `-movflags +faststart` does. For files from other muxers, here the
//! shared-link copy Media Foundation writes. Works through the file in a stream with only the
//! `moov` in memory, and writes a new file next to it that replaces the old one when done.

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;

/// Boxes whose children hold the chunk offset tables.
const CONTAINERS: [&[u8; 4]; 5] = [b"moov", b"trak", b"mdia", b"minf", b"stbl"];
/// A `moov` larger than this isn't one of ours, so nothing gets read into memory blindly.
pub(crate) const MAX_MOOV: u64 = 64 << 20;

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

/// Read just the next header in a bounded region, advancing past its payload. This can
/// walk the movie's nested headers without reading the media or individual sample sizes.
pub(super) fn next_box(file: &mut File, rest: &mut Range<u64>) -> io::Result<Option<([u8; 4], Range<u64>)>> {
    let at = rest.start;
    if rest.end - at < 8 {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(at))?;
    let mut head = [0u8; 8];
    file.read_exact(&mut head)?;
    let kind = head[4..8].try_into().unwrap();
    let (size, header) = match u32::from_be_bytes(head[..4].try_into().unwrap()) {
        0 => (rest.end - at, 8),
        1 => {
            if rest.end - at < 16 {
                return Err(invalid("short extended size"));
            }
            file.read_exact(&mut head)?;
            (u64::from_be_bytes(head), 16)
        }
        size => (size as u64, 8),
    };
    if size < header || size > rest.end - at {
        return Err(invalid("damaged MP4 box"));
    }
    rest.start += size;
    Ok(Some((kind, at + header..rest.start)))
}

/// Top-level boxes as (type, start, length).
pub(crate) fn top_level(file: &mut File) -> io::Result<Vec<([u8; 4], u64, u64)>> {
    let mut rest = 0..file.metadata()?.len();
    let mut boxes = Vec::new();
    let mut at = 0;
    while let Some((kind, body)) = next_box(file, &mut rest)? {
        boxes.push((kind, at, body.end - at));
        at = body.end;
    }
    Ok(boxes)
}

/// Write a front index using offsets relative to the media payload, then add the measured
/// header length in place. Only a file crossing 4 GiB because of its header needs a second pass.
pub(super) fn front_index(prefix: u64, payload: u64, mut build: impl FnMut(bool) -> io::Result<Vec<u8>>) -> io::Result<Vec<u8>> {
    let mut wide = payload > u32::MAX as u64;
    loop {
        let mut index = build(wide)?;
        if index.len() as u64 > MAX_MOOV {
            return Err(invalid("index too large"));
        }
        let data_at = prefix + index.len() as u64 + 16; // extended mdat header
        let end = payload.checked_add(data_at).ok_or_else(|| invalid("file too large"))?;
        if !wide && end > u32::MAX as u64 {
            wide = true;
            continue;
        }
        shift_offsets(&mut index[8..], data_at, &(0..u64::MAX))?;
        return Ok(index);
    }
}

/// Adds `shift` to every chunk offset under `data`, a run of boxes, that points into `moved`.
fn shift_offsets(data: &mut [u8], shift: u64, moved: &Range<u64>) -> io::Result<()> {
    shift_children(data, shift, moved, 0)
}

fn shift_children(mut data: &mut [u8], shift: u64, moved: &Range<u64>, depth: usize) -> io::Result<()> {
    if depth > CONTAINERS.len() {
        return Err(invalid("too many nested MP4 boxes"));
    }
    while data.len() >= 8 {
        let size = u32::from_be_bytes(data[..4].try_into().unwrap());
        let kind: [u8; 4] = data[4..8].try_into().unwrap();
        let (size, header) = match size {
            0 => (data.len(), 8),
            1 => {
                let bytes = data.get(8..16).ok_or_else(|| invalid("short extended size"))?;
                let size = usize::try_from(u64::from_be_bytes(bytes.try_into().unwrap())).map_err(|_| invalid("box too large"))?;
                (size, 16)
            }
            _ => (size as usize, 8),
        };
        if size < header || size > data.len() {
            return Err(invalid("damaged box in moov"));
        }
        let (this, rest) = data.split_at_mut(size);
        data = rest;
        let body = &mut this[header..];
        if CONTAINERS.iter().any(|c| **c == kind) {
            shift_children(body, shift, moved, depth + 1)?;
        } else if &kind == b"stco" || &kind == b"co64" {
            let wide = &kind == b"co64";
            let width = if wide { 8 } else { 4 };
            let count = u32::from_be_bytes(body.get(4..8).ok_or_else(|| invalid("short stco"))?.try_into().unwrap()) as usize;
            if count > (body.len() - 8) / width {
                return Err(invalid("short stco"));
            }
            for entry in body[8..].chunks_exact_mut(width).take(count) {
                let v = if wide { u64::from_be_bytes(entry.try_into().unwrap()) } else { u32::from_be_bytes(entry.try_into().unwrap()) as u64 };
                if !moved.contains(&v) {
                    continue;
                }
                let v = v.checked_add(shift).ok_or_else(|| invalid("bad chunk offset"))?;
                if wide {
                    entry.copy_from_slice(&v.to_be_bytes());
                } else {
                    let v = u32::try_from(v).map_err(|_| invalid("file too large to move its index"))?;
                    entry.copy_from_slice(&v.to_be_bytes());
                }
            }
        }
    }
    Ok(())
}

fn copy_range(from: &mut File, to: &mut impl Write, start: u64, length: u64) -> io::Result<()> {
    if length == 0 {
        return Ok(());
    }
    from.seek(SeekFrom::Start(start))?;
    let capacity = length.min(1 << 20) as usize;
    let copied = io::copy(&mut BufReader::with_capacity(capacity, from.take(length)), to)?;
    if copied != length {
        return Err(invalid("file ended early"));
    }
    Ok(())
}

/// Does nothing if the `moov` already comes first. True if the file was rewritten.
pub fn faststart(path: &Path) -> io::Result<bool> {
    let mut file = File::open(path)?;
    let boxes = top_level(&mut file)?;
    let moov = boxes.iter().position(|b| &b.0 == b"moov").ok_or_else(|| invalid("no moov"))?;
    let mdat = boxes.iter().position(|b| &b.0 == b"mdat").ok_or_else(|| invalid("no mdat"))?;
    if moov < mdat {
        return Ok(false);
    }
    let (_, moov_start, moov_len) = boxes[moov];
    if moov_len > MAX_MOOV {
        return Err(invalid("moov too large"));
    }
    let mut index = vec![0u8; moov_len as usize];
    file.seek(SeekFrom::Start(moov_start))?;
    file.read_exact(&mut index)?;
    // Everything between the first mdat and the moov moves down by the moov's length. What comes
    // after the moov (another mdat, say) stays where it is.
    let insert = boxes[mdat].1;
    // A zero size means through EOF, which is no longer true after moving the box.
    let header = match u32::from_be_bytes(index[..4].try_into().unwrap()) {
        0 => {
            index[..4].copy_from_slice(&(moov_len as u32).to_be_bytes());
            8
        }
        1 => 16,
        _ => 8,
    };
    shift_offsets(&mut index[header..], moov_len, &(insert..moov_start))?;

    let end = file.metadata()?.len();
    let temporary = path.with_extension("faststart.tmp");
    let temp = File::create_new(&temporary)?;
    let result = (|| {
        let mut out = BufWriter::with_capacity(1 << 20, temp);
        copy_range(&mut file, &mut out, 0, insert)?;
        out.write_all(&index)?;
        copy_range(&mut file, &mut out, insert, moov_start - insert)?;
        copy_range(&mut file, &mut out, moov_start + moov_len, end - moov_start - moov_len)?;
        out.into_inner().map_err(|e| e.into_error())?.sync_all()
    })();
    drop(file);
    if let Err(e) = result.and_then(|()| std::fs::rename(&temporary, path)) {
        let _ = std::fs::remove_file(&temporary);
        return Err(e);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_with(name: &str, data: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("tape-faststart-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, data).unwrap();
        path
    }

    fn boxes_of(name: &str, data: &[u8]) -> io::Result<Vec<([u8; 4], u64, u64)>> {
        top_level(&mut File::open(file_with(name, data))?)
    }

    use super::super::boxes::{bx, full, Put};

    /// A moov with nothing in it but one chunk offset table.
    fn index(wide: bool, offsets: &[u64]) -> Vec<u8> {
        let mut out = Vec::new();
        bx(&mut out, b"moov", |o| {
            bx(o, b"trak", |o| {
                bx(o, b"mdia", |o| {
                    bx(o, b"minf", |o| {
                        bx(o, b"stbl", |o| {
                            full(o, if wide { b"co64" } else { b"stco" }, 0, 0, |o| {
                                o.u32(offsets.len() as u32);
                                for &at in offsets {
                                    if wide {
                                        o.u64(at);
                                    } else {
                                        o.u32(at as u32);
                                    }
                                }
                            });
                        });
                    });
                });
            });
        });
        out
    }

    #[test]
    fn front_index_uses_the_actual_header_at_the_32_bit_boundary() {
        let prefix = 40;
        let narrow = index(false, &[0, 4096]);
        let base = prefix + narrow.len() as u64 + 16;
        let payload = u32::MAX as u64 - base;
        let build = |wide| Ok(index(wide, &[0, 4096]));
        assert_eq!(front_index(prefix, payload, build).unwrap(), index(false, &[base, base + 4096]));
        let wider = prefix + index(true, &[0, 4096]).len() as u64 + 16;
        assert_eq!(front_index(prefix, payload + 1, build).unwrap(), index(true, &[wider, wider + 4096]));
        assert!(front_index(prefix, u64::MAX, build).is_err());
    }

    #[test]
    fn moving_a_final_zero_or_extended_size_moov_keeps_the_media_visible() {
        for extended in [false, true] {
            let mut data = Vec::new();
            bx(&mut data, b"ftyp", |o| o.zeros(8));
            let at = data.len() as u64 + 8;
            bx(&mut data, b"mdat", |o| o.extend_from_slice(b"DATA"));
            let body = index(false, &[at]);
            let size = body.len() as u64 + if extended { 8 } else { 0 };
            data.u32(u32::from(extended));
            data.extend_from_slice(b"moov");
            if extended {
                data.u64(size);
            }
            data.extend_from_slice(&body[8..]);
            let path = file_with(if extended { "extended.mp4" } else { "to-end.mp4" }, &data);
            assert!(faststart(&path).unwrap());
            let moved = std::fs::read(&path).unwrap();
            let boxes = top_level(&mut File::open(&path).unwrap()).unwrap();
            assert_eq!(boxes[1], (*b"moov", 16, size));
            assert_eq!(boxes[2], (*b"mdat", 16 + size, 12));
            assert_eq!(&moved[(at + size) as usize..], b"DATA");
            assert_eq!(&moved[16 + size as usize - 4..16 + size as usize], &((at + size) as u32).to_be_bytes());
        }
    }

    #[test]
    fn deeply_nested_boxes_and_busy_temporary_files_are_refused() {
        let mut nested = index(false, &[0]);
        for _ in 0..8 {
            let mut parent = Vec::new();
            bx(&mut parent, b"trak", |o| o.extend_from_slice(&nested));
            nested = parent;
        }
        assert!(shift_offsets(&mut nested, 1, &(0..1000)).is_err());

        let mut data = Vec::new();
        bx(&mut data, b"mdat", |o| o.extend_from_slice(b"DATA"));
        data.extend_from_slice(&index(false, &[8]));
        let path = file_with("busy.mp4", &data);
        let temp = path.with_extension("faststart.tmp");
        std::fs::write(&temp, b"another writer").unwrap();
        assert!(faststart(&path).is_err());
        assert_eq!(std::fs::read(path).unwrap(), data);
        assert_eq!(std::fs::read(temp).unwrap(), b"another writer");
    }

    #[test]
    fn media_after_the_index_keeps_its_place() {
        for wide in [false, true] {
            let length = index(wide, &[0, 0]).len() as u64;
            let mut data = Vec::new();
            bx(&mut data, b"ftyp", |o| o.zeros(8));
            let first = data.len() as u64 + 8;
            bx(&mut data, b"mdat", |o| o.extend_from_slice(b"AAAA"));
            let second = data.len() as u64 + length + 8;
            data.extend_from_slice(&index(wide, &[first, second]));
            bx(&mut data, b"mdat", |o| o.extend_from_slice(b"BBBB"));
            let path = file_with(if wide { "split-64.mp4" } else { "split-32.mp4" }, &data);
            assert!(faststart(&path).unwrap());
            let moved = std::fs::read(&path).unwrap();
            assert_eq!(moved.len(), data.len());
            let kinds: Vec<[u8; 4]> = top_level(&mut File::open(&path).unwrap()).unwrap().iter().map(|b| b.0).collect();
            assert_eq!(kinds, [*b"ftyp", *b"moov", *b"mdat", *b"mdat"]);
            let expect = index(wide, &[first + length, second]);
            assert_eq!(&moved[16..16 + length as usize], expect);
            assert_eq!(&moved[(first + length) as usize..][..4], b"AAAA");
            assert_eq!(&moved[second as usize..][..4], b"BBBB");
        }
    }

    #[test]
    fn offsets_that_would_overflow_are_refused() {
        let mut wide = index(true, &[u64::MAX - 1]);
        assert!(shift_offsets(&mut wide[8..], 100, &(0..u64::MAX)).is_err());
        let mut narrow = index(false, &[u32::MAX as u64]);
        assert!(shift_offsets(&mut narrow[8..], 100, &(0..u64::MAX)).is_err());
        // Outside what moves, it's left as it was.
        assert!(shift_offsets(&mut wide[8..], 100, &(0..1000)).is_ok());
        assert_eq!(wide, index(true, &[u64::MAX - 1]));
    }

    #[test]
    fn box_sizes_that_wrap_or_overrun_are_damage() {
        let ftyp = [0, 0, 0, 8, b'f', b't', b'y', b'p'];
        // A 64-bit size that wraps the offset past zero.
        let mut wraps = ftyp.to_vec();
        wraps.extend_from_slice(&[0, 0, 0, 1, b'm', b'd', b'a', b't']);
        wraps.extend_from_slice(&(u64::MAX - 3).to_be_bytes());
        assert!(boxes_of("wraps.mp4", &wraps).is_err());
        // A 64-bit size too small to hold its own header.
        let mut tiny = ftyp.to_vec();
        tiny.extend_from_slice(&[0, 0, 0, 1, b'm', b'd', b'a', b't']);
        tiny.extend_from_slice(&8u64.to_be_bytes());
        assert!(boxes_of("tiny.mp4", &tiny).is_err());
        // Past the end of the file.
        let mut long = ftyp.to_vec();
        long.extend_from_slice(&[0, 0, 0, 100, b'm', b'o', b'o', b'v']);
        assert!(boxes_of("long.mp4", &long).is_err());
        assert!(faststart(&file_with("wraps2.mp4", &wraps)).is_err());
        // And a sound file still reads.
        assert_eq!(boxes_of("ok.mp4", &ftyp).unwrap().len(), 1);
    }
}
