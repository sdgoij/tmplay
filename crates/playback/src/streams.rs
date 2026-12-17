//! The media stream properties as the "stats for nerds" report names them.
//!
//! `player` owns the overlay's text and cannot see `media` (ADR 001); the
//! surfaces fill the report from these conversions so both agree on how a
//! transfer or rotation is named.

use frame::Rotation;
use media::{AudioInfo, Hdr, VideoInfo};
use player::report;

/// The video track's report row values.
pub fn video(info: &VideoInfo) -> report::Video {
    report::Video {
        codec: info.codec.to_owned(),
        width: info.width,
        height: info.height,
        bit_depth: info.bit_depth,
        frame_rate: info.frame_rate.map(|rate| (rate.numerator(), rate.denominator())),
        hdr: info.hdr.map(|hdr| match hdr {
            Hdr::Pq => "PQ",
            Hdr::Hlg => "HLG",
        }),
        rotation: match info.rotation {
            Rotation::None => None,
            Rotation::Clockwise90 => Some(90),
            Rotation::Clockwise180 => Some(180),
            Rotation::Clockwise270 => Some(270),
        },
    }
}

/// The audio track's report row values.
pub fn audio(info: &AudioInfo) -> report::Audio {
    report::Audio {
        codec: info.codec.to_owned(),
        rate: info.rate,
        channels: info.channels,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use media::FrameRate;

    #[test]
    fn a_video_stream_keeps_its_fractional_rate_and_readable_hdr_names() {
        let info = VideoInfo {
            width: 1920,
            height: 1080,
            frame_rate: FrameRate::new(24_000, 1_001),
            rotation: Rotation::Clockwise90,
            codec: "hevc",
            bit_depth: 10,
            hdr: Some(Hdr::Pq),
        };
        let video = video(&info);
        assert_eq!(video.codec, "hevc");
        assert_eq!((video.width, video.height), (1920, 1080));
        assert_eq!(video.bit_depth, 10);
        assert_eq!(video.frame_rate, Some((24_000, 1_001)));
        assert_eq!(video.hdr, Some("PQ"));
        assert_eq!(video.rotation, Some(90));
    }

    #[test]
    fn no_rotation_and_hlg_map_cleanly() {
        let info = VideoInfo {
            width: 16,
            height: 16,
            frame_rate: None,
            rotation: Rotation::None,
            codec: "av1",
            bit_depth: 8,
            hdr: Some(Hdr::Hlg),
        };
        let video = video(&info);
        assert_eq!(video.rotation, None);
        assert_eq!(video.hdr, Some("HLG"));
        assert_eq!(video.frame_rate, None);
    }

    #[test]
    fn an_audio_stream_maps_its_codec_rate_and_channels() {
        let audio = audio(&AudioInfo {
            rate: 48_000,
            channels: 6,
            codec: "aac",
        });
        assert_eq!(audio.codec, "aac");
        assert_eq!(audio.rate, 48_000);
        assert_eq!(audio.channels, 6);
    }
}
