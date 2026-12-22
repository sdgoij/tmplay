//! Loopback HLS integration for both media backends.
//!
//! The media bytes are the committed synthetic `testsrc.mp4`; the playlist
//! partitions that same fixture into an initialization range and an `mdat`
//! range. Tests own their server and never download media.
#![allow(clippy::expect_used)]

use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

use frame::Size;
use io::Location;
#[cfg(feature = "pure-rust")]
use media::MediaError;
use media::{Media, Poll, VideoFrame};
use testkit::{HttpRequest, HttpResponse, HttpServer};

fn fixture_bytes() -> Vec<u8> {
    fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/testsrc/testsrc.mp4"))
        .expect("read the committed synthetic fixture")
}

fn hls_fixture_bytes(name: &str) -> Vec<u8> {
    fs::read(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/hls")
            .join(name),
    )
    .expect("read the committed HLS fixture")
}

fn hls_fixture_text(name: &str) -> String {
    fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/hls")
            .join(name),
    )
    .expect("read the committed HLS playlist")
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
        .header("Content-Type", "video/mp4")
}

fn manifest(body: &str) -> HttpResponse {
    HttpResponse::new(200, body.as_bytes().to_vec()).header("Content-Type", "application/vnd.apple.mpegurl")
}

fn hls_server() -> HttpServer {
    let bytes = fixture_bytes();
    let low_bytes = b"low variant".to_vec();
    HttpServer::spawn(move |request| {
        match request.path.as_str() {
            "/master.m3u8" => manifest(
                "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=900\nhigh.m3u8\n",
            ),
            "/fallback.m3u8" => manifest(
                "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=900\nlive.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=100\nhigh.m3u8\n",
            ),
            "/live.m3u8" => manifest("#EXTM3U\n#EXTINF:1,\nlow.mp4\n"),
            "/low.m3u8" => manifest(
                "#EXTM3U\n#EXTINF:1,\nlow.mp4\n#EXT-X-ENDLIST\n",
            ),
            "/high.m3u8" => manifest(
                "#EXTM3U\n#EXT-X-MAP:URI=\"media.mp4\",BYTERANGE=\"974@0\"\n#EXTINF:1,\n#EXT-X-BYTERANGE:11946@974\nmedia.mp4\n#EXT-X-ENDLIST\n",
            ),
            "/sequential.m3u8" => manifest(
                "#EXTM3U\n#EXTINF:1,\n#EXT-X-BYTERANGE:100@0\nsequential.mp4\n#EXT-X-ENDLIST\n",
            ),
            "/low.mp4" => range_response(&request, &low_bytes),
            "/media.mp4" => range_response(&request, &bytes),
            "/sequential.mp4" => HttpResponse::new(200, bytes.clone()),
            _ => HttpResponse::new(404, Vec::new()),
        }
    })
    .expect("loopback HLS server")
}

fn fmp4_server() -> HttpServer {
    let playlist = hls_fixture_text("fmp4/fmp4.m3u8");
    let init = hls_fixture_bytes("fmp4/init.mp4");
    let segment = hls_fixture_bytes("fmp4/fmp40.m4s");
    HttpServer::spawn(move |request| match request.path.as_str() {
        "/fmp4.m3u8" => manifest(&playlist),
        "/mime" => manifest(&playlist),
        "/tags" => HttpResponse::new(200, playlist.as_bytes().to_vec()).header("Content-Type", "text/plain"),
        "/init.mp4" => range_response(&request, &init),
        "/fmp40.m4s" => range_response(&request, &segment),
        _ => HttpResponse::new(404, Vec::new()),
    })
    .expect("loopback fMP4 HLS server")
}

fn fmp4_multi_server() -> HttpServer {
    let playlist = hls_fixture_text("fmp4_multi/fmp4.m3u8");
    let init = hls_fixture_bytes("fmp4_multi/init.mp4");
    let first = hls_fixture_bytes("fmp4_multi/fmp40.m4s");
    let second = hls_fixture_bytes("fmp4_multi/fmp41.m4s");
    HttpServer::spawn(move |request| match request.path.as_str() {
        "/fmp4.m3u8" => manifest(&playlist),
        "/init.mp4" => range_response(&request, &init),
        "/fmp40.m4s" => range_response(&request, &first),
        "/fmp41.m4s" => range_response(&request, &second),
        _ => HttpResponse::new(404, Vec::new()),
    })
    .expect("loopback multi-segment fMP4 HLS server")
}

fn ts_server() -> HttpServer {
    let playlist = hls_fixture_text("ts/ts.m3u8");
    let segment = hls_fixture_bytes("ts/ts0.ts");
    HttpServer::spawn(move |request| match request.path.as_str() {
        "/ts.m3u8" => manifest(&playlist),
        "/ts0.ts" => range_response(&request, &segment),
        _ => HttpResponse::new(404, Vec::new()),
    })
    .expect("loopback MPEG-TS HLS server")
}

fn next(media: &Media) -> VideoFrame {
    match media.video(Duration::from_secs(5)) {
        Poll::Ready(frame) => frame,
        other => panic!("a frame is missing: {other:?}"),
    }
}

#[test]
fn master_selects_the_highest_bandwidth_variant_and_reconstructs_ranges() {
    let server = hls_server();
    let location = Location::Http(server.url_for("master.m3u8"));
    let mut source = io::open(&location).expect("the HLS master opens");
    assert!(source.is_seekable());
    assert_eq!(source.byte_len(), Some(fixture_bytes().len() as u64));
    assert_eq!(source.content_hint(), Some("mp4"));

    let mut bytes = Vec::new();
    source.read_to_end(&mut bytes).expect("read the HLS stream");
    assert_eq!(bytes, fixture_bytes());

    source
        .seek(std::io::SeekFrom::Start(974))
        .expect("seek to the media range");
    let mut tail = Vec::new();
    source.read_to_end(&mut tail).expect("read the media range");
    assert_eq!(tail, fixture_bytes()[974..]);

    let requests = server.requests().expect("request snapshot");
    assert!(requests.iter().any(|request| request.path == "/high.m3u8"));
    assert!(!requests.iter().any(|request| request.path == "/low.m3u8"));
}

fn play_and_seek(location: Location) {
    let mut media = Media::open(location).expect("the HLS fixture opens");
    media.start(Size::new(80, 45), false).expect("the decode thread starts");

    let first = next(&media);
    assert_eq!(first.image.size(), Size::new(80, 45));

    let seek = Duration::from_millis(500);
    media.seek(seek);
    let frame = next(&media);
    let time = Duration::from_nanos(frame.pts_nanos);
    assert!(time >= seek, "{time:?}");
    assert!(time < Duration::from_millis(600), "{time:?}");
}

#[test]
fn master_skips_a_deferred_variant() {
    let server = hls_server();
    let location = Location::Http(server.url_for("fallback.m3u8"));
    let mut source = io::open(&location).expect("the compatible variant opens");
    let mut bytes = Vec::new();
    source.read_to_end(&mut bytes).expect("read the compatible variant");
    assert_eq!(bytes, fixture_bytes());
    let requests = server.requests().expect("request snapshot");
    assert!(requests.iter().any(|request| request.path == "/live.m3u8"));
    assert!(requests.iter().any(|request| request.path == "/high.m3u8"));
}

#[test]
fn remote_manifest_detection_uses_mime_and_tags() {
    let server = fmp4_server();
    let mut expected = hls_fixture_bytes("fmp4/init.mp4");
    expected.extend_from_slice(&hls_fixture_bytes("fmp4/fmp40.m4s"));
    for path in ["mime", "tags"] {
        let location = Location::Http(server.url_for(path));
        let mut source = io::open(&location).expect("the manifest opens");
        let mut bytes = Vec::new();
        source.read_to_end(&mut bytes).expect("read the manifest stream");
        assert_eq!(bytes, expected);
    }
}

#[test]
fn byte_range_on_a_sequential_source_has_an_explicit_error() {
    let server = hls_server();
    let location = Location::Http(server.url_for("sequential.m3u8"));
    let error = match io::open(&location) {
        Err(error) => error,
        Ok(_) => panic!("a byte range on a sequential source must not open"),
    };
    assert!(matches!(error, io::IoError::Unsupported { .. }), "{error:?}");
    assert!(error.to_string().contains("seekable"), "{error}");
}

#[test]
fn hls_map_and_byte_ranges_play_and_seek() {
    let server = hls_server();
    play_and_seek(Location::Http(server.url_for("master.m3u8")));
}

#[test]
fn fmp4_source_reconstructs_and_seeks() {
    let server = fmp4_server();
    let location = Location::Http(server.url_for("fmp4.m3u8"));
    let mut source = io::open(&location).expect("the fMP4 HLS source opens");
    let mut bytes = Vec::new();
    source.read_to_end(&mut bytes).expect("read the fMP4 HLS stream");
    let mut expected = hls_fixture_bytes("fmp4/init.mp4");
    expected.extend_from_slice(&hls_fixture_bytes("fmp4/fmp40.m4s"));
    assert_eq!(bytes, expected);

    source
        .seek(std::io::SeekFrom::Start(846))
        .expect("seek to the fMP4 media segment");
    let mut tail = Vec::new();
    source.read_to_end(&mut tail).expect("read the fMP4 media segment");
    assert_eq!(tail, hls_fixture_bytes("fmp4/fmp40.m4s"));
}

#[test]
fn fmp4_hls_playback_and_seek() {
    let server = fmp4_server();
    play_and_seek(Location::Http(server.url_for("fmp4.m3u8")));
}

#[test]
fn multi_segment_fmp4_hls_playback_and_seek() {
    let server = fmp4_multi_server();
    play_and_seek(Location::Http(server.url_for("fmp4.m3u8")));
}

#[cfg(feature = "ffmpeg")]
#[test]
fn mpeg_ts_plays_in_the_ffmpeg_backend() {
    let server = ts_server();
    let location = Location::Http(server.url_for("ts.m3u8"));
    let mut media = Media::open(location).expect("the MPEG-TS HLS fixture opens");
    media.start(Size::new(80, 45), false).expect("the decode thread starts");
    let frame = next(&media);
    assert_eq!(frame.image.size(), Size::new(80, 45));
}

#[test]
fn local_hls_fmp4_playback_and_seek() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/hls/fmp4/fmp4.m3u8");
    play_and_seek(Location::from_path(&path));
}

#[cfg(feature = "pure-rust")]
#[test]
fn mpeg_ts_has_an_explicit_pure_backend_error() {
    let server = ts_server();
    let location = Location::Http(server.url_for("ts.m3u8"));
    let error = match Media::open(location) {
        Err(error) => error,
        Ok(_) => panic!("pure MPEG-TS must not play"),
    };
    assert!(
        matches!(&error, MediaError::CodecUnavailable { codec } if codec == "mpeg-ts"),
        "{error:?}"
    );
    assert!(error.to_string().contains("mpeg-ts"), "{error}");
}
