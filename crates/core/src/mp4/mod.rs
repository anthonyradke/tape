//! MP4 output, written by hand so no part of tape needs ffmpeg.
//!
//! Recordings use the hybrid layout: the file is a valid fragmented MP4 the whole time it is
//! being written, so a crash or power cut costs at most the last two seconds. Finishing appends
//! a normal `moov` and rewrites two box headers in place, leaving an ordinary MP4 with no copy.
//! Clips are written in one go with the `moov` first so they start instantly when shared.

mod boxes;
pub mod chapters;
pub mod faststart;
pub mod repair;
pub mod trim;
pub mod codec;
mod writer;

pub use writer::{write_clip, Mp4Writer};
pub(crate) use writer::write_clip_until;

/// Write and sync a complete movie beside its destination before making it
/// visible. Interrupted operations leave unique names that startup can clean up.
/// Use a normal file even on Windows, where a movie may be larger than RAM.
pub(crate) fn stage<T>(
    destination: &std::path::Path,
    suffix: &str,
    write: impl FnOnce(&mut std::io::BufWriter<std::fs::File>) -> std::io::Result<T>,
) -> std::io::Result<(tempfile::TempPath, T)> {
    let directory = destination.parent().unwrap_or_else(|| std::path::Path::new("."));
    let temp = tempfile::Builder::new().prefix(".tape-").suffix(suffix).make_in(directory, |name| std::fs::File::create_new(name))?;
    let (file, path) = temp.into_parts();
    let mut out = std::io::BufWriter::with_capacity(1 << 20, file);
    let value = write(&mut out)?;
    out.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    Ok((path, value))
}
