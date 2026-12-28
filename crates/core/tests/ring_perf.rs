//! cargo test --release -j 2 -p tape-core --test ring_perf -- --ignored --nocapture
//! Timings include dropping each snapshot. The engine freezes blocks under the
//! capture lock, then walks the selected packets while writing the file.

use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tape_core::packet::{AudioFormat, Codec, Packet, Tracks, VideoFormat, AAC_FRAME, AUDIO_RATE};
use tape_core::ring::Ring;

fn measure<T>(label: &str, mut work: impl FnMut() -> T) {
    let mut run = |n| {
        let start = Instant::now();
        for _ in 0..n {
            black_box(work());
        }
        start.elapsed()
    };
    let mut n = 1;
    while run(n) < Duration::from_millis(15) {
        n *= 2;
    }
    let mut samples = [0.0; 7];
    for ns in &mut samples {
        *ns = run(n).as_secs_f64() * 1e9 / n as f64;
    }
    samples.sort_by(f64::total_cmp);
    println!("{label:32} {:12.1} ns/op (median, 7 x {n})", samples[3]);
}

// Each packet has its own reference count. Small stand-in payloads keep the hour-long
// fixture cheap. Selection only reads packet metadata and clones the Arc.
fn feed(ring: &mut Ring, tracks: &Tracks, frame: i64, audio: &mut i64) {
    let fps = i64::from(tracks.video.fps);
    let key = frame % (2 * fps) == 0;
    ring.push(Packet { track: 0, pts: frame, key, data: Arc::new(vec![0; 64]) }, tracks);
    let rate = i64::from(AUDIO_RATE);
    while *audio <= frame * rate / fps - rate * 150 / 1000 {
        for track in 1..=tracks.audio.len() as u8 {
            ring.push(Packet { track, pts: *audio, key: true, data: Arc::new(vec![0; 8]) }, tracks);
        }
        *audio += AAC_FRAME as i64;
    }
}

#[test]
#[ignore = "release microbenchmark"]
fn replay() {
    for (window, fps, audio_tracks) in [(120, 60, 1), (1200, 120, 2), (3600, 120, 2)] {
        let tracks = Tracks {
            video: VideoFormat { codec: Codec::H264, width: 1920, height: 1080, fps, config: vec![] },
            audio: vec![AudioFormat { name: String::new(), asc: vec![] }; audio_tracks],
        };
        let mut ring = Ring::new(window);
        let mut audio = 0;
        // The save point is fixed while another 200 ms of video and delayed audio arrive.
        let frames = i64::from((window + 8) * fps + fps / 5);
        for frame in 0..frames {
            feed(&mut ring, &tracks, frame, &mut audio);
        }
        let end = ring.newest_video_us() - 200_000;
        assert!(ring.audio_reached(end, audio_tracks));
        let full = ring.snapshot_until(window, end).len();
        let short = ring.snapshot_until(30, end).len();
        println!("\n{window}s, {fps} fps, AAC x{audio_tracks}, {full} packets, {short} in short clip");
        measure("full status", || black_box(&ring).clip_seconds(black_box(window)));
        measure("30s snapshot", || black_box(&ring).snapshot_until(30, black_box(end)));
        measure("full snapshot", || black_box(&ring).snapshot_until(window, black_box(end)));

        let saved = ring.freeze_until(window, end).unwrap();
        assert_eq!(saved.iter().count(), full);

        measure("freeze 30s", || black_box(&ring).freeze_until(30, black_box(end)));
        measure("freeze full", || black_box(&ring).freeze_until(window, black_box(end)));
        measure("freeze full + walk", || {
            let clip = black_box(&ring).freeze_until(window, black_box(end)).unwrap();
            clip.iter().map(|p| p.pts).sum::<i64>()
        });

        // Include the first write while a save still owns the oldest and newest blocks.
        let append = Instant::now();
        feed(&mut ring, &tracks, frames, &mut audio);
        println!("first ingest during save         {:12.1} ns", append.elapsed().as_secs_f64() * 1e9);
        assert_eq!(saved.iter().count(), full);
        drop(saved);

        ring.cut_to(end - 6_000_000);
        assert!((ring.clip_seconds(window) - 6.2).abs() < 1e-6);
        measure("status 6s after cut", || black_box(&ring).clip_seconds(black_box(window)));
        measure("snapshot 6s after cut", || black_box(&ring).snapshot_until(window, black_box(end)));
        ring.cut();
        assert_eq!(ring.clip_seconds(window), 0.0);
        measure("status immediately after cut", || black_box(&ring).clip_seconds(black_box(window)));

        let mut frame = frames + 1;
        // The engine polls every 500 ms. Include packet allocation and expiry between
        // polls and advance the cut once a minute so it stays in the buffer.
        let mut polls = 0;
        measure("500 ms ingest + status", || {
            if polls % 120 == 0 {
                ring.cut();
            }
            for _ in 0..fps / 2 {
                feed(&mut ring, &tracks, frame, &mut audio);
                frame += 1;
            }
            polls += 1;
            black_box(&ring).clip_seconds(black_box(window))
        });

        // Per video tick, including its share of audio.
        let mut tick = |ring: &mut Ring| {
            feed(ring, &tracks, frame, &mut audio);
            frame += 1;
        };
        measure("time eviction", || tick(&mut ring));

        // Shrink with a full save in flight. Don't include the mux or last
        // reference drop in the time that holds up capture.
        ring.restore_cut(None, ring.cut_us().unwrap());
        let held = ring.freeze_until(window, ring.newest_video_us()).unwrap();
        let count = held.iter().count();
        let shrink = Instant::now();
        ring.set_length(5);
        println!("shrink during save               {:12.1} ns", shrink.elapsed().as_secs_f64() * 1e9);
        assert_eq!(held.iter().count(), count);
        drop(held);

        ring.set_max_bytes(Some(32));
        measure("cap below one GOP", || tick(&mut ring));
    }
}
