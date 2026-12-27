//! The video thread. One loop does everything in order (capture, convert, encode), so nothing
//! needs locking and the D3D11 context stays on one thread.

use std::sync::atomic::Ordering;

use tape_core::mp4::codec::parse_frame;
use tape_core::packet::{from_micros, VideoFormat};
use tape_core::settings::{CaptureMethod, Settings};
use windows::core::PCWSTR;
use windows::Win32::System::Threading::{
    AvSetMmThreadCharacteristicsW, GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};

use super::capture::{Capture, CaptureError, Duplication, GraphicsCapture};
use super::convert::Converter;
use super::encoder::{Encoder, KEYFRAME_SECONDS};
use super::gfx::{self, Gfx, OutputInfo};
use crate::backend::{VideoContext, VideoStats};
use crate::log;

/// Between attempts to reopen capture, which fails for as long as a UAC prompt is up.
const REOPEN_US: i64 = 500_000;
/// Consecutive failures before Auto tries the other API.
const AUTO_ATTEMPTS: u32 = 3;
/// Past this much lag the loop stops trying to catch up and counts the frames as dropped.
const MAX_LAG_FRAMES: i64 = 2;

struct CaptureRetry {
    automatic: bool,
    graphics: bool,
    attempts: u32,
}

impl CaptureRetry {
    fn new(method: CaptureMethod) -> Self {
        Self { automatic: method == CaptureMethod::Auto, graphics: method == CaptureMethod::Graphics, attempts: 0 }
    }

    fn failed(&mut self, stats: &VideoStats, error: CaptureError) {
        log!("capture: {}", error.message());
        let refused = matches!(error, CaptureError::Refused(_));
        // The lock screen and disconnected monitors say nothing about the capture method.
        stats.transient.store(!refused, Ordering::Relaxed);
        *stats.problem.lock().unwrap() = Some(error.message().to_string());
        self.attempts = if self.automatic && refused { self.attempts + 1 } else { 0 };
        if self.attempts >= AUTO_ATTEMPTS {
            self.graphics = !self.graphics;
            self.attempts = 0;
            log!("capture: switching to {}", if self.graphics { "Windows Graphics Capture" } else { "Desktop Duplication" });
        }
    }

    // Reopening can succeed even if every subsequent acquisition fails. Only a fresh
    // converted image establishes that capture actually recovered.
    fn recovered(&mut self, stats: &VideoStats) {
        self.attempts = 0;
        stats.transient.store(false, Ordering::Relaxed);
        *stats.problem.lock().unwrap() = None;
    }
}

/// Asks the scheduler to treat this thread as media work, so a busy game can't starve it.
pub fn raise_thread(task: &str) {
    let name: Vec<u16> = task.encode_utf16().chain([0]).collect();
    let mut index = 0;
    unsafe {
        let _ = AvSetMmThreadCharacteristicsW(PCWSTR(name.as_ptr()), &mut index);
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
}

fn open_capture(
    gfx: &Gfx,
    output: &OutputInfo,
    settings: &Settings,
    use_graphics: bool,
) -> Result<Box<dyn Capture>, CaptureError> {
    if use_graphics {
        Ok(Box::new(GraphicsCapture::open(gfx, output, settings.show_cursor)?))
    } else {
        Ok(Box::new(Duplication::open(gfx, output, settings.show_cursor)?))
    }
}

pub fn run(settings: &Settings, ctx: &VideoContext) -> Result<(), String> {
    // The live bitrate wins over the one these settings were made with: after a failure the worker
    // starts over with the settings it was spawned with, which may be older.
    let mut settings = settings.clone();
    let live = |fallback: u32| match ctx.bitrate_mbps.load(Ordering::Relaxed) {
        0 => fallback,
        mbps => mbps,
    };
    settings.bitrate_mbps = live(settings.bitrate_mbps);
    let settings = &mut settings;
    super::com_init();
    raise_thread("Capture");

    let mut output = if ctx.exact_monitor { gfx::find_exact(&settings.monitor)? } else { gfx::find(&settings.monitor)? };
    if !output.is_nvidia() {
        return Err(format!("{} is connected to {}, not an NVIDIA GPU", output.id, output.gpu));
    }
    let gfx = Gfx::new(&output.adapter)?;
    let mut encoder = Encoder::new(&gfx)?;
    let limit = encoder.max_size(settings.codec)?;
    let (width, height) = settings.output_size(output.width, output.height, limit);
    let wanted = settings.output_size(output.width, output.height, (u32::MAX, u32::MAX));
    if wanted != (width, height) {
        log!("video: {}x{} is over the encoder's {}x{} limit, scaled to fit", wanted.0, wanted.1, limit.0, limit.1);
    }
    let mut converter = Converter::new(&gfx, width, height)?;
    let target = converter.target().clone();
    encoder.initialize(&target, settings, width, height)?;

    ctx.stats.width.store(width, Ordering::Relaxed);
    ctx.stats.height.store(height, Ordering::Relaxed);
    log!("video: {} at {width}x{height} {} fps {:?} {} Mbps on {}", output.id, settings.fps, settings.codec, settings.bitrate_mbps, output.gpu);

    let mut retry = CaptureRetry::new(settings.capture);
    let mut capture: Option<Box<dyn Capture>> = None;
    let mut waiting_for_image = true;
    let mut next_open = 0i64;

    let fps = settings.fps;
    let period = 1_000_000.0 / fps as f64;
    let mut format = VideoFormat { codec: settings.codec, width, height, fps, config: Vec::new() };
    let start_us = ctx.clock.now_us();
    let mut tick = 0i64;
    let mut last_pts = i64::MIN;
    let mut force_key = true;
    let mut key_due = 0;
    let mut has_image = false;
    // The bitrate changed in place, and the parameter sets of the next keyframe may differ.
    let mut retuned = false;

    while !ctx.stop.load(Ordering::Relaxed) {
        ctx.stats.beat(&ctx.clock);
        let due = start_us + (tick as f64 * period) as i64;

        // Let Windows coalesce updates until the next output frame. On a fast display,
        // copying each refresh here would throw away several full textures per encode.
        loop {
            let now = ctx.clock.now_us();
            if capture.is_none() && now >= next_open {
                next_open = now + REOPEN_US;
                let opened = match gfx::current(&output.adapter, &output.id) {
                    gfx::Current::Found(fresh) => {
                        output = fresh;
                        open_capture(&gfx, &output, settings, retry.graphics)
                    }
                    gfx::Current::Missing => Err(CaptureError::Transient("The monitor is off or disconnected".into())),
                    // The engine restarts the pipeline, which makes a new device on the right GPU.
                    gfx::Current::Elsewhere => return Err(format!("{} changed GPUs, starting capture again", output.id)),
                };
                match opened {
                    Ok(c) => {
                        *ctx.stats.method.lock().unwrap() = c.method().to_string();
                        log!("capture of {}: {}", output.id, c.method());
                        capture = Some(c);
                        waiting_for_image = true;
                    }
                    Err(e) => {
                        // Capture can't open on a device lost to a GPU reset, however often it's
                        // tried, and before the first image there's no encoding to fail and say so.
                        if let Err(removed) = unsafe { gfx.device.GetDeviceRemovedReason() } {
                            return Err(format!("the GPU was reset: {removed}"));
                        }
                        retry.failed(&ctx.stats, e);
                    }
                }
            }
            // DXGI can need a refresh to publish accumulated changes after
            // ReleaseFrame. Spend the last part of the wait in AcquireNextFrame.
            // Graphics Capture has a queue, so just sample it at the deadline.
            let lead = if capture.is_some() && !retry.graphics { (period as i64 / 2).min(4_000) } else { 0 };
            let sleep = due - ctx.clock.now_us() - lead;
            if sleep <= 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_micros(sleep as u64));
        }

        let wait_ms = ((due - ctx.clock.now_us()).max(0) as u32).div_ceil(1000);
        let frame = capture.as_mut().map(|c| c.next(wait_ms).map(|source| (source, c.turn())));
        let began = ctx.clock.now_us();
        let mut updated = false;
        if let Some(frame) = frame {
            match frame {
                Err(e) => {
                    if let Err(removed) = unsafe { gfx.device.GetDeviceRemovedReason() } {
                        return Err(format!("the GPU was reset: {removed}"));
                    }
                    // Keep the last converted image through a UAC prompt or mode switch.
                    retry.failed(&ctx.stats, e);
                    capture = None;
                }
                Ok((None, _)) => {}
                Ok((Some(source), turn)) => match converter.convert(&source, turn) {
                    Ok(()) => {
                        updated = true;
                        has_image = true;
                        if waiting_for_image {
                            retry.recovered(&ctx.stats);
                            waiting_for_image = false;
                        }
                    }
                    Err(e) => {
                        if let Err(removed) = unsafe { gfx.device.GetDeviceRemovedReason() } {
                            return Err(format!("the GPU was reset: {removed}"));
                        }
                        // An image the video processor won't take, as Desktop Duplication can hand
                        // over mid mode switch. Like a capture failure, the last image carries on
                        // while capture opens again, instead of the whole pipeline restarting.
                        retry.failed(&ctx.stats, CaptureError::Refused(e));
                        capture = None;
                    }
                },
            }
        }
        // The output texture is undefined until the first conversion.
        if has_image && live(settings.bitrate_mbps) != settings.bitrate_mbps {
            // Same session, so no gap and the replay buffer stays. A failure here ends the
            // pipeline, and the restart that follows opens a new session at the new bitrate.
            settings.bitrate_mbps = live(settings.bitrate_mbps);
            encoder.set_bitrate(settings)?;
            log!("video: bitrate now {} Mbps, same session", settings.bitrate_mbps);
            retuned = true;
        }
        if has_image {
            let pts = from_micros(due, fps).max(last_pts + 1);
            last_pts = pts;
            // NVENC counts submitted frames, so bound keyframe spacing on the
            // timeline too when replay holds a still picture across many ticks.
            force_key |= ctx.sink.take_keyframe_request() || pts >= key_due;
            let data = if !updated && !force_key && !retuned && ctx.sink.hold_video(pts) {
                Vec::new()
            } else {
                encoder.encode(pts as u64, force_key)?
            };
            if !data.is_empty() {
                let parsed = parse_frame(settings.codec, &data);
                // Parameter sets are repeated on every keyframe and nowhere else, which makes them
                // a test for keyframes that works the same for all three codecs.
                let key = parsed.config.is_some();
                if key {
                    force_key = false;
                    key_due = pts + i64::from(fps * KEYFRAME_SECONDS);
                }
                if format.config.is_empty() {
                    format.config = parsed.config.unwrap_or_default();
                } else if retuned && key {
                    // The first keyframe at the new bitrate. Parameter sets that changed with it
                    // (a higher level, say) can't share a track with the old ones, so the sink
                    // takes them as a new format.
                    retuned = false;
                    let config = parsed.config.clone().unwrap_or_default();
                    if config != format.config {
                        log!("video: parameter sets changed with the bitrate");
                        format.config = config;
                    }
                }
                if format.config.is_empty() {
                    force_key = true; // nothing can be written until the parameter sets are known
                } else {
                    ctx.stats.bytes.fetch_add(parsed.sample.len() as u64, Ordering::Relaxed);
                    ctx.sink.video(&format, pts, key, parsed.sample);
                    ctx.stats.encoded.fetch_add(1, Ordering::Relaxed);
                    ctx.stats.running.store(true, Ordering::Relaxed);
                }
            }
        }
        let now = ctx.clock.now_us();
        ctx.stats.encode_us.store((now - began) as u32, Ordering::Relaxed);
        if (now - began) as f64 > period {
            ctx.stats.late.fetch_add(1, Ordering::Relaxed);
        }

        tick += 1;
        let behind = ((now - start_us) as f64 / period) as i64 - tick;
        if behind > MAX_LAG_FRAMES {
            // Seconds of lag is the PC waking from sleep, not frames lost to load.
            if behind < fps as i64 * 2 {
                ctx.stats.dropped.fetch_add(behind as u64, Ordering::Relaxed);
            }
            tick += behind;
        }
    }
    ctx.stats.running.store(false, Ordering::Relaxed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquisition_failures_switch_apis_until_a_fresh_image_arrives() {
        let stats = VideoStats::default();
        let mut retry = CaptureRetry::new(CaptureMethod::Auto);
        let fail = || CaptureError::Refused("no frame".to_owned());
        for _ in 0..AUTO_ATTEMPTS {
            retry.failed(&stats, fail());
        }
        assert!(retry.graphics);
        assert_eq!(stats.problem.lock().unwrap().as_deref(), Some("no frame"));
        retry.failed(&stats, fail());
        retry.recovered(&stats);
        assert_eq!(retry.attempts, 0);
        assert!(stats.problem.lock().unwrap().is_none());
        for _ in 0..AUTO_ATTEMPTS {
            retry.failed(&stats, fail());
        }
        assert!(!retry.graphics);
    }

    #[test]
    fn pauses_break_a_failure_streak_and_explicit_settings_are_respected() {
        let stats = VideoStats::default();
        let mut retry = CaptureRetry::new(CaptureMethod::Auto);
        retry.failed(&stats, CaptureError::Refused("failed".to_owned()));
        retry.failed(&stats, CaptureError::Transient("locked".to_owned()));
        assert_eq!(retry.attempts, 0);
        assert!(stats.transient.load(Ordering::Relaxed));
        retry.recovered(&stats);
        assert!(!stats.transient.load(Ordering::Relaxed));
        let mut pinned = CaptureRetry::new(CaptureMethod::Graphics);
        for _ in 0..AUTO_ATTEMPTS {
            pinned.failed(&stats, CaptureError::Refused("failed".to_owned()));
        }
        assert!(pinned.graphics);
    }
}
