//! A wall-clock measurement of the playback pipeline at the reference
//! geometry: decode the committed 1080p30 clip, scale it to 800x480, and
//! base64-encode every frame.
//!
//! It asserts nothing about speed. The numbers go to `docs/perf.md` and the
//! commit body; the gate never runs it:
//!
//! ```text
//! cargo test -p tmplay --release --test measure -- --ignored --nocapture
//! ```

// A test may `expect` with a message; production code may not.
#![allow(clippy::expect_used)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use frame::Size;
use kitty::{Compression, Encoder, Format, Frame, Placement, PlacementId, Quiet};
use media::{Media, Poll};

/// 80x24 cells at 10x20 px, the plan's reference terminal.
const TARGET: Size = Size::new(800, 480);
const COLUMNS: u32 = 80;
const ROWS: u32 = 24;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../media/fixtures/testsrc/1080p30.mp4")
}

fn av1_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../media/fixtures/av1/av1_10bit.mkv")
}

fn hevc_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../media/fixtures/hevc/hevc_10bit.mkv")
}

fn vp9_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../media/fixtures/vp9/vp9_10bit.mkv")
}

struct Measured {
    /// Open, decoder build and the first decoded-and-scaled frame.
    startup: Duration,
    frames: u64,
    /// Decode, scale and encode for every frame after the first.
    streamed: Duration,
    bytes: u64,
    peak_kb: Option<u64>,
}

fn measure(path: PathBuf, compression: Compression) -> Measured {
    let started = Instant::now();
    let mut media = Media::open(path).expect("the fixture opens");
    media.start(TARGET, false).expect("the decode thread starts");

    let mut first = None;
    while first.is_none() {
        match media.video(Duration::from_secs(5)) {
            Poll::Ready(frame) => first = Some(frame),
            Poll::Empty => {}
            Poll::Failed(error) => panic!("decode failed: {error}"),
        }
    }
    let startup = started.elapsed();
    drop(first);

    let mut encoder = Encoder::new();
    let image = encoder.allocate();
    let placement = Placement::new()
        .with_id(PlacementId::new(1).expect("a placement id"))
        .cells(COLUMNS, ROWS)
        .stay()
        .transient();

    let stream_started = Instant::now();
    let mut frames = 0u64;
    let mut bytes = 0u64;
    loop {
        match media.video(Duration::from_millis(50)) {
            Poll::Ready(frame) => {
                assert_eq!(frame.image.size(), TARGET, "the decoder scaled to the target");
                let picture = Frame::new(TARGET.width, TARGET.height, Format::Rgb24, frame.image.data());
                let encoded = encoder
                    .transmit_and_display(image, picture, placement, compression, Quiet::SuppressAll)
                    .expect("an encoded frame");
                frames = frames.saturating_add(1);
                bytes = bytes.saturating_add(u64::try_from(encoded.len()).expect("a length"));
            }
            Poll::Empty => {
                if media.finished() {
                    break;
                }
            }
            Poll::Failed(error) => panic!("decode failed: {error}"),
        }
    }

    Measured {
        startup,
        frames,
        streamed: stream_started.elapsed(),
        bytes,
        peak_kb: peak_rss_kb(),
    }
}

/// Presents the measurement in the order the budget table reads.
fn report(label: &str, measured: &Measured) {
    let frames = measured.frames.max(1);
    let per_frame = measured.streamed / u32::try_from(frames).unwrap_or(u32::MAX);
    let fps_x10 = u64::try_from(
        u128::from(measured.frames)
            .saturating_mul(10_000_000_000)
            .checked_div(measured.streamed.as_nanos().max(1))
            .unwrap_or(0),
    )
    .unwrap_or(u64::MAX);
    let bytes_per_frame = measured.bytes.checked_div(measured.frames).unwrap_or(0);
    let peak = match measured.peak_kb {
        Some(kb) => format!("{kb} kB"),
        None => "not sampled on this host".to_owned(),
    };

    println!(
        "measure {label}: startup={} us, frames={}, stream={} ms, \
         {} us/frame, {}.{} fps, {} bytes/frame, peak rss {peak}",
        measured.startup.as_micros(),
        measured.frames,
        measured.streamed.as_millis(),
        per_frame.as_micros(),
        fps_x10 / 10,
        fps_x10 % 10,
        bytes_per_frame,
    );
}

/// Peak resident set from this process, for the memory budget. Linux exposes
/// the high-water mark; other hosts report nothing rather than a guess.
#[cfg(unix)]
fn peak_rss_kb() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|line| {
        let rest = line.strip_prefix("VmHWM:")?;
        rest.split_whitespace().next()?.parse().ok()
    })
}

#[cfg(not(unix))]
fn peak_rss_kb() -> Option<u64> {
    None
}

// Each configuration is its own test so `--exact` runs it alone and the peak
// resident set belongs to one playback; running both in one process makes the
// second figure the high-water mark of both.

#[test]
#[ignore = "a wall-clock measurement; run with --ignored --nocapture"]
fn measure_a_1080p30_file_at_800x480_without_compression() {
    report("none", &measure(fixture(), Compression::None));
}

#[test]
#[ignore = "a wall-clock measurement; run with --ignored --nocapture"]
fn measure_a_1080p30_file_at_800x480_with_zlib() {
    report("zlib-1", &measure(fixture(), Compression::Zlib { level: 1 }));
}

/// The AV1 10-bit fixture through dav1d: the decode path the H.264 rows above
/// do not cover, 160x90 scaled up to the reference geometry.
#[test]
#[ignore = "a wall-clock measurement; run with --ignored --nocapture"]
fn measure_the_av1_ten_bit_file_at_800x480_with_zlib() {
    report(
        "av1-10bit zlib-1",
        &measure(av1_fixture(), Compression::Zlib { level: 1 }),
    );
}

/// The HEVC 10-bit fixture: the decode path the H.264 and AV1 rows do not
/// cover, 160x90 scaled up to the reference geometry.
#[test]
#[ignore = "a wall-clock measurement; run with --ignored --nocapture"]
fn measure_the_hevc_ten_bit_file_at_800x480_with_zlib() {
    report(
        "hevc-10bit zlib-1",
        &measure(hevc_fixture(), Compression::Zlib { level: 1 }),
    );
}

/// The VP9 10-bit fixture: the decode path the H.264, AV1 and HEVC rows do not
/// cover, 160x90 scaled up to the reference geometry.
#[test]
#[ignore = "a wall-clock measurement; run with --ignored --nocapture"]
fn measure_the_vp9_ten_bit_file_at_800x480_with_zlib() {
    report(
        "vp9-10bit zlib-1",
        &measure(vp9_fixture(), Compression::Zlib { level: 1 }),
    );
}

/// Decode, scale and encode at the sizes a resizing window passes through,
/// with no terminal attached. If this stays well under a 33 ms interval, the
/// terminal's own draw is what limits a large window, not this process.
#[test]
#[ignore = "a wall-clock measurement; run with --ignored --nocapture"]
fn measure_the_pipeline_at_several_targets() {
    let targets = [
        Size::new(800, 480),
        Size::new(1333, 750),
        Size::new(1920, 1080),
        Size::new(2560, 1440),
    ];

    for target in targets {
        let started = Instant::now();
        let mut media = Media::open(fixture()).expect("the fixture opens");
        media.start(target, false).expect("the decode thread starts");

        let mut encoder = Encoder::new();
        let image = encoder.allocate();
        let placement = Placement::new()
            .with_id(PlacementId::new(1).expect("a placement id"))
            .cells(80, 24)
            .stay()
            .transient();

        let mut frames = 0u64;
        let mut encode = Duration::ZERO;
        let mut bytes = 0u64;
        loop {
            match media.video(Duration::from_millis(50)) {
                Poll::Ready(frame) => {
                    assert_eq!(frame.image.size(), target, "the decoder scaled to the target");
                    let picture = Frame::new(target.width, target.height, Format::Rgb24, frame.image.data());
                    let timed = Instant::now();
                    let encoded = encoder
                        .transmit_and_display(
                            image,
                            picture,
                            placement,
                            Compression::Zlib { level: 1 },
                            Quiet::SuppressAll,
                        )
                        .expect("an encoded frame");
                    encode = encode.saturating_add(timed.elapsed());
                    frames = frames.saturating_add(1);
                    bytes = bytes.saturating_add(u64::try_from(encoded.len()).expect("a length"));
                }
                Poll::Empty => {
                    if media.finished() {
                        break;
                    }
                }
                Poll::Failed(error) => panic!("decode failed: {error}"),
            }
        }

        let total = started.elapsed();
        let count = u32::try_from(frames.max(1)).unwrap_or(u32::MAX);
        println!(
            "pipeline {}x{} ({} px): {} frames, {} us/frame total, {} us/frame encode, {} bytes/frame",
            target.width,
            target.height,
            target.area(),
            frames,
            (total / count).as_micros(),
            (encode / count).as_micros(),
            bytes.checked_div(frames.max(1)).unwrap_or(0),
        );
    }
}
