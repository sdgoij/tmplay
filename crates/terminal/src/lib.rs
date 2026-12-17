//! The terminal boundary: raw mode, the alternate screen, capability and size
//! probes, the reply parser, and raw input.
//!
//! This crate writes the bytes a player asks it to write and returns what the
//! terminal said. It never decodes media and never builds a frame. The one
//! protocol dependency is `kitty`, used for the probe commands; the geometry
//! dependency is `frame`, because a measured cell is a `frame::CellMetrics`.
//!
//! The probe is a conversation, not a guess: the kitty query plus primary
//! device attributes, feature queries, and `CSI 14 t`/`CSI 16 t`/`CSI 18 t`.
//! Every reply arrives on the same stdin stream as the user's keys, so one
//! parser classifies both.

pub mod capabilities;
pub mod color;
pub mod input;
pub mod probe;
pub mod reply;
pub mod session;
pub mod size;

pub use capabilities::{Capabilities, Features, Protocol, SizeSource};
pub use color::Depth;
pub use input::{InputEvent, InputParser, InputReader, Key};
pub use probe::{MAX_PROBE_TIMEOUT, ProbeError, ProbeResult, probe, probe_sequence};
pub use reply::{KittyReply, Reply, ReplyParser};
pub use session::{RawMode, Session, SessionError};
pub use size::TerminalSize;
