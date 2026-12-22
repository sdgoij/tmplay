//! Loopback transport integration for both media backends.
//!
// A test may `expect` with a message; production code may not.
#![allow(clippy::expect_used)]

use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use frame::Size;
use io::Location;
use media::{Media, Poll, VideoFrame};
use testkit::{HttpRequest, HttpResponse, HttpServer, StallGate};

const PAGE_BYTES: u64 = 256 * 1024;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(name)
}

fn fixture_bytes(name: &str) -> Vec<u8> {
    fs::read(fixture(name)).expect("read the committed fixture")
}

fn parse_range(value: &str) -> Option<(u64, u64)> {
    let rest = value.trim().strip_prefix("bytes=")?;
    let (start, end) = rest.split_once('-')?;
    Some((start.parse().ok()?, end.parse().ok()?))
}

fn range_response(request: &HttpRequest, bytes: &[u8]) -> HttpResponse {
    let Some(range) = request.range.as_ref() else {
        return HttpResponse::new(200, bytes.to_vec()).header("Accept-Ranges", "bytes");
    };
    let Some((start, end)) = parse_range(range) else {
        return HttpResponse::new(400, Vec::new());
    };
    if bytes.is_empty() || start >= bytes.len() as u64 {
        return HttpResponse::new(416, Vec::new());
    }
    let end = end.min(bytes.len() as u64 - 1);
    let body = bytes[start as usize..=end as usize].to_vec();
    HttpResponse::new(206, body)
        .header("Accept-Ranges", "bytes")
        .header("Content-Range", format!("bytes {start}-{end}/{}", bytes.len()))
}

fn range_server(bytes: Vec<u8>) -> HttpServer {
    let server_bytes = bytes.clone();
    HttpServer::spawn(move |request| range_response(&request, &server_bytes)).expect("loopback range server")
}

fn next(media: &Media) -> VideoFrame {
    match media.video(Duration::from_secs(5)) {
        Poll::Ready(frame) => frame,
        other => panic!("a frame is missing: {other:?}"),
    }
}

fn range_fixture_opens_and_seeks_without_new_requests(
    name: &str,
    seek: Duration,
    cache_bytes: u64,
    frame_count: usize,
) {
    let server = range_server(fixture_bytes(name));
    let location = Location::Http(server.url_for(name));
    let mut media = Media::open_with_cache_bytes(location, cache_bytes).expect("the remote fixture opens");
    let initial_requests = server.requests().expect("request snapshot").len();
    assert!(
        initial_requests <= 3,
        "initial open used {initial_requests} requests: {:?}",
        server.requests().expect("request snapshot")
    );

    media.start(Size::new(80, 45), false).expect("the decode thread starts");
    for _ in 0..frame_count {
        let _ = next(&media);
    }
    let requests_before_seek = server.requests().expect("request snapshot").len();
    media.seek(seek);
    let frame = next(&media);
    let time = Duration::from_nanos(frame.pts_nanos);
    assert!(time >= seek, "{time:?}");
    assert!(time < seek + Duration::from_millis(100), "{time:?}");
    let requests_after_seek = server.requests().expect("request snapshot");
    assert_eq!(
        requests_after_seek.len(),
        requests_before_seek,
        "a seek inside cached pages must not issue another request: {:?}",
        requests_after_seek
    );
}

#[test]
fn range_backed_mp4_opens_and_seeks_without_new_requests() {
    range_fixture_opens_and_seeks_without_new_requests(
        "transport/moov_tail.mp4",
        Duration::from_secs(2),
        6 * PAGE_BYTES,
        150,
    );
}

#[test]
fn range_backed_matroska_opens_and_seeks_without_new_requests() {
    range_fixture_opens_and_seeks_without_new_requests("vp9/vp9_8bit.mkv", Duration::from_millis(500), PAGE_BYTES, 10);
}

#[test]
fn sequential_200_opens_and_reads_without_seek() {
    let bytes = fixture_bytes("testsrc/testsrc.mp4");
    let server_bytes = bytes.clone();
    let server = HttpServer::spawn(move |_| HttpResponse::new(200, server_bytes.clone())).expect("loopback server");
    let location = Location::Http(server.url_for("testsrc.mp4"));
    let mut media = Media::open_with_cache_bytes(location, PAGE_BYTES).expect("the sequential fixture opens");
    media.start(Size::new(80, 45), false).expect("the decode thread starts");

    let frame = next(&media);
    assert_eq!(frame.image.size(), Size::new(80, 45));
    assert_eq!(server.requests().expect("request snapshot").len(), 1);
}

#[test]
fn local_files_ignore_cache_bytes() {
    let media = Media::open_with_cache_bytes(fixture("testsrc/testsrc.mp4"), 0).expect("the local fixture opens");
    assert!(media.info().video.is_some());
    assert!(
        media.transport_stats().is_none(),
        "plain local files do not show transport rows"
    );
}

#[cfg(feature = "pure-rust")]
#[test]
fn remote_audio_skips_embedded_cover_probing() {
    let server = range_server(fixture_bytes("audio/tone-cover-png.mp3"));
    let location = Location::Http(server.url_for("tone-cover-png.mp3"));
    let media = Media::open_with_cache_bytes(location, PAGE_BYTES).expect("remote audio opens");

    assert!(media.info().audio.is_some(), "the remote audio stream is present");
    assert!(!media.has_cover(), "remote cover probing must be skipped");
}

#[test]
fn a_stalled_range_stays_live_in_media_stats_and_resumes() {
    let bytes = fixture_bytes("transport/moov_tail.mp4");
    let gate = StallGate::new();
    let stalled = Arc::new(AtomicBool::new(false));
    let server_bytes = bytes.clone();
    let server_stalled = Arc::clone(&stalled);
    let server_gate = Arc::clone(&gate);
    let server = HttpServer::spawn(move |request| {
        let response = range_response(&request, &server_bytes);
        if server_stalled.load(Ordering::Relaxed) && request.range.is_some() {
            return response.hold_until(Arc::clone(&server_gate));
        }
        response
    })
    .expect("loopback range server");
    let location = Location::Http(server.url_for("moov_tail.mp4"));
    let mut media = Media::open_with_cache_bytes(location, PAGE_BYTES).expect("the remote fixture opens");
    media.start(Size::new(80, 45), false).expect("the decode thread starts");
    for _ in 0..150 {
        let _ = next(&media);
    }

    let before = media.stats();
    let requests_before = server.requests().expect("request snapshot").len();
    stalled.store(true, Ordering::Relaxed);
    let seek = Duration::from_secs(2);
    media.seek(seek);
    server
        .wait_for_requests(requests_before + 1)
        .expect("the urgent request reaches the loopback server");

    // The source has moved into FFmpeg/Symphonia. This snapshot must read the
    // shared atomics, not the one-time value captured before the move.
    let during = media.stats();
    assert!(during.rebuffering, "{during:?}");
    assert!(during.cache_misses > before.cache_misses, "{before:?} {during:?}");

    gate.release();
    let frame = next(&media);
    assert!(Duration::from_nanos(frame.pts_nanos) >= seek, "{frame:?}");
    assert!(!media.stats().rebuffering, "{:?}", media.stats());
}

#[test]
fn cache_memory_stays_within_the_configured_budget() {
    let bytes = (0..4 * PAGE_BYTES)
        .map(|index| (index % 251) as u8)
        .collect::<Vec<u8>>();
    let server = range_server(bytes.clone());
    let location = Location::Http(server.url());
    let mut source = io::open_with_cache_bytes(&location, PAGE_BYTES).expect("a tiny-budget source");
    let mut read = Vec::new();
    source.read_to_end(&mut read).expect("read every page");
    assert_eq!(read, bytes);

    let stats = source.stats();
    assert!(stats.cached_pages <= 1, "{stats:?}");
    assert_eq!(stats.cache_bytes, PAGE_BYTES, "{stats:?}");
    assert!(stats.cache_bytes <= stats.cache_budget_bytes, "{stats:?}");
}
