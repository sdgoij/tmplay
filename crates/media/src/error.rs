//! The media layer's error type.
//!
//! The variants are what the binary maps to exit codes: an unreadable file or
//! a container with neither audio nor video stream is 5, and a missing or
//! failing decoder is 4 (see `docs/plan.md`).

use std::fmt;

use frame::Size;
use io::Location;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaError {
    /// The global libav initialisation failed, which is a link-level problem.
    Init { message: String },
    /// The container could not be opened or read.
    Open { location: Location, message: String },
    /// The container opened but has no usable audio or video stream.
    NoStream { location: Location },
    /// No decoder for the stream's codec is compiled into this FFmpeg.
    CodecUnavailable { codec: String },
    /// A decoder exists but could not be opened for this stream.
    Decoder { codec: String, message: String },
    /// The decoder failed while producing a frame.
    Decode { codec: String, message: String },
    /// A decoder refused a packet and had no frame to drain, which would spin.
    Stalled { codec: String },
    /// The decode thread could not be spawned or had already stopped.
    Worker { message: String },
    /// The requested position could not be reached.
    Seek { message: String },
    /// A frame was requested before a target size was set.
    TargetMissing,
    /// A target size with no pixels cannot be the layout's geometry.
    EmptyTarget,
    /// A decoded frame ended up with a geometry other than the target.
    Geometry { expected: Size, actual: Size },
    /// The decoder produced a surface this layer cannot copy.
    Surface { message: String },
    /// An owned image could not be built from the decoded pixels.
    Image(frame::FrameError),
}

impl MediaError {
    pub(crate) fn open(location: &Location, error: impl fmt::Display) -> Self {
        Self::Open {
            location: location.clone(),
            message: error.to_string(),
        }
    }

    pub(crate) fn no_stream(location: &Location) -> Self {
        Self::NoStream {
            location: location.clone(),
        }
    }

    pub(crate) fn codec_unavailable(codec: &'static str) -> Self {
        Self::CodecUnavailable {
            codec: codec.to_owned(),
        }
    }

    #[cfg(feature = "ffmpeg")]
    pub(crate) fn decoder(codec: &'static str, error: impl fmt::Display) -> Self {
        Self::Decoder {
            codec: codec.to_owned(),
            message: error.to_string(),
        }
    }

    #[cfg(feature = "ffmpeg")]
    pub(crate) fn decode(codec: &'static str, error: impl fmt::Display) -> Self {
        Self::Decode {
            codec: codec.to_owned(),
            message: error.to_string(),
        }
    }

    pub(crate) fn seek(error: impl fmt::Display) -> Self {
        Self::Seek {
            message: error.to_string(),
        }
    }
}

impl fmt::Display for MediaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Init { message } => write!(formatter, "FFmpeg did not initialise: {message}"),
            Self::Open { location, message } => {
                write!(formatter, "cannot open {}: {message}", location.display())
            }
            Self::NoStream { location } => {
                write!(formatter, "{} has no audio or video stream", location.display())
            }
            Self::CodecUnavailable { codec } => {
                write!(formatter, "no decoder for {codec} is linked into this build")
            }
            Self::Decoder { codec, message } => {
                write!(formatter, "cannot open the {codec} decoder: {message}")
            }
            Self::Decode { codec, message } => {
                write!(formatter, "decoding {codec} failed: {message}")
            }
            Self::Stalled { codec } => write!(formatter, "the {codec} decoder refused a packet and produced no frame"),
            Self::Worker { message } => {
                write!(formatter, "the decode thread failed: {message}")
            }
            Self::Seek { message } => write!(formatter, "cannot seek: {message}"),
            Self::TargetMissing => formatter.write_str("the decoder has no target size; call set_target first"),
            Self::EmptyTarget => formatter.write_str("the decoder target has no pixels"),
            Self::Geometry { expected, actual } => write!(
                formatter,
                "a decoded {}x{} frame does not match the {}x{} target",
                actual.width, actual.height, expected.width, expected.height
            ),
            Self::Surface { message } => {
                write!(formatter, "the decoder produced an unusable surface: {message}")
            }
            Self::Image(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for MediaError {}

impl From<frame::FrameError> for MediaError {
    fn from(error: frame::FrameError) -> Self {
        Self::Image(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_stream_names_the_file() {
        let location = Location::from_path(std::path::Path::new("clip.mkv"));
        let error = MediaError::no_stream(&location);
        assert_eq!(error.to_string(), "clip.mkv has no audio or video stream");
    }

    #[test]
    fn a_missing_codec_names_it() {
        let error = MediaError::codec_unavailable("av1");
        assert!(error.to_string().contains("av1"));
    }

    #[test]
    fn a_geometry_mismatch_shows_both_sizes() {
        let error = MediaError::Geometry {
            expected: Size::new(80, 45),
            actual: Size::new(81, 45),
        };
        assert_eq!(
            error.to_string(),
            "a decoded 81x45 frame does not match the 80x45 target"
        );
    }
}
