//! The engine process. It owns capture, encoding, the replay buffer and recording, and takes
//! commands as JSON lines on stdin. It runs apart from the UI so that a crash or hang in a
//! graphics driver can be recovered from by replacing this process. Anything that merely
//! returns an error is handled here without losing the process.

pub mod backend;
mod engine;
pub mod fake;
pub mod log;
mod mix;
mod quality;
pub mod rotation;
#[cfg(windows)]
mod win;

use std::sync::Arc;

use backend::Backend;
use tape_core::settings::Settings;

pub use engine::run;

pub fn platform_backend() -> Arc<dyn Backend> {
    #[cfg(windows)]
    {
        if std::env::var_os("TAPE_FAKE").is_none() {
            return Arc::new(win::Windows::new());
        }
    }
    Arc::new(fake::Fake::from_env())
}

/// Entry point for `tape --engine`.
pub fn main() -> i32 {
    std::panic::set_hook(Box::new(|info| log::line(&format!("panic: {info}"))));
    let backend = platform_backend();
    engine::run(backend, std::io::BufReader::new(std::io::stdin()), std::io::stdout())
}

/// Entry point for `tape --self-test <file> [settings.json]`, which needs no UI, so it runs on a
/// build machine. It's always a process of its own: a process can only duplicate an output once,
/// so inside a running engine the test would collide with replay and blame Desktop Duplication.
pub fn self_test(path: &std::path::Path, settings: Option<&std::path::Path>) -> i32 {
    let backend = platform_backend();
    // Read the way the app reads it, so the test runs with the settings the app does.
    let (settings, dropped) = match settings.and_then(|p| std::fs::read_to_string(p).ok()) {
        Some(text) => Settings::from_json_lenient(&text),
        None => (Settings::default(), false),
    };
    let mut report = backend.self_test(&settings.normalized());
    if dropped {
        report = format!("{}\n\nSettings\n  Some of the settings file couldn't be read, so defaults stood in for that part\n", report.trim_end());
    }
    match std::fs::write(path, &report) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}\n{report}");
            1
        }
    }
}

/// Entry point for `tape --share-copy <clip> <out.mp4> [log] [--range <start> <end>]`, which makes
/// the copy a shared link uploads, of the whole clip or the part between two times in seconds. A process of its own for the same reason as the engine: it drives the GPU's decoder
/// and encoder, and a driver crash there mustn't take the app down. Reports JSON lines on
/// stdout: `{"progress":0.5}`, then `{"done":{...}}` or `{"error":"..."}`.
pub fn share_copy(input: &std::path::Path, output: &std::path::Path, range: Option<(f64, f64)>) -> i32 {
    use std::io::Write;
    let emit = |value: serde_json::Value| {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{value}");
        let _ = out.flush();
    };
    let mut progress = |p: f64| emit(serde_json::json!({ "progress": p }));
    match publish_share(output, |work| copy_for_sharing(input, work, range, &mut progress)) {
        Ok((width, height, seconds, path)) => {
            log::line(&format!("share copy of {} done by {path}: {width}x{height}, {seconds:.1} s", input.display()));
            emit(serde_json::json!({ "done": { "width": width, "height": height, "seconds": seconds } }));
            0
        }
        Err(e) => {
            log::line(&format!("share copy of {} failed: {e}", input.display()));
            emit(serde_json::json!({ "error": e }));
            1
        }
    }
}

/// Entry point for `tape --gpu-load <seconds> [--loops <n>] [--pid <engine pid>]`, the GPU load
/// the performance test measures tape against. A process of its own for the same reason as the
/// engine. Without `--loops` it first finds a load that keeps the GPU busy. Reports one JSON line
/// on stdout: `{"done":{...}}` (a `tape_core::perf::LoadResult`) or `{"error":"..."}`.
pub fn gpu_load(seconds: f64, loops: Option<u32>, engine_pid: Option<u32>) -> i32 {
    let line = match run_load(seconds, loops, engine_pid) {
        Ok(result) => serde_json::json!({ "done": result }),
        Err(e) => {
            log::line(&format!("GPU load failed: {e}"));
            serde_json::json!({ "error": e })
        }
    };
    println!("{line}");
    i32::from(line.get("error").is_some())
}

#[cfg(windows)]
fn run_load(seconds: f64, loops: Option<u32>, engine_pid: Option<u32>) -> Result<tape_core::perf::LoadResult, String> {
    if std::env::var_os("TAPE_FAKE").is_some() {
        return Ok(fake::gpu_load(seconds, loops));
    }
    win::load::run(seconds, loops, engine_pid)
}

#[cfg(not(windows))]
fn run_load(seconds: f64, loops: Option<u32>, _engine_pid: Option<u32>) -> Result<tape_core::perf::LoadResult, String> {
    Ok(fake::gpu_load(seconds, loops))
}

// The converter can delete and recreate its scratch file on a codec retry. Never give
// it the requested destination, which could be the source or an existing recording.
fn publish_share<T>(output: &std::path::Path, encode: impl FnOnce(&std::path::Path) -> Result<T, String>) -> Result<T, String> {
    if output.try_exists().map_err(|e| e.to_string())? {
        return Err("A file already exists at the share destination.".into());
    }
    let dir = output.parent().unwrap_or_else(|| std::path::Path::new("."));
    let work = tempfile::Builder::new().prefix(".tape-").suffix(".mp4")
        .make_in(dir, |p| std::fs::File::create_new(p)).map_err(|e| e.to_string())?.into_temp_path();
    let result = encode(&work)?;
    work.persist_noclobber(output).map_err(|e| e.error.to_string())?;
    Ok(result)
}

type Range = Option<(f64, f64)>;

#[cfg(windows)]
fn copy_for_sharing(input: &std::path::Path, output: &std::path::Path, range: Range, progress: &mut dyn FnMut(f64)) -> Result<(u32, u32, f64, &'static str), String> {
    if std::env::var_os("TAPE_FAKE").is_some() {
        return fake::share_copy(input, output, range, progress);
    }
    let copied = win::share::share_copy(input, output, range, progress)?;
    Ok((copied.width, copied.height, copied.seconds, copied.path))
}

#[cfg(not(windows))]
fn copy_for_sharing(input: &std::path::Path, output: &std::path::Path, range: Range, progress: &mut dyn FnMut(f64)) -> Result<(u32, u32, f64, &'static str), String> {
    fake::share_copy(input, output, range, progress)
}

#[cfg(test)]
mod share_tests {
    use super::publish_share;
    use std::fs;

    #[test]
    fn sharing_never_overwrites_an_existing_or_concurrent_destination() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("clip.mp4");
        fs::write(&output, b"original").unwrap();
        assert!(publish_share::<()>(&output, |_| panic!("must not start")).is_err());
        assert_eq!(fs::read(&output).unwrap(), b"original");
        fs::remove_file(&output).unwrap();

        let copy = publish_share(&output, |work| {
            assert_ne!(work, output);
            fs::write(work, b"converted").unwrap();
            fs::write(&output, b"other save").unwrap();
            Ok(())
        });
        assert!(copy.is_err());
        assert_eq!(fs::read(&output).unwrap(), b"other save");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_failed_conversion_leaves_no_output_and_can_be_retried() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("clip.mp4");
        let failed = publish_share::<()>(&output, |work| {
            fs::write(work, b"partial").unwrap();
            Err("conversion interrupted".into())
        });
        assert!(failed.is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        publish_share(&output, |work| {
            fs::write(work, b"finished").unwrap();
            assert!(!output.exists());
            Ok(())
        }).unwrap();
        assert_eq!(fs::read(&output).unwrap(), b"finished");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
