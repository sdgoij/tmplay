//! Composition for the player: layout, the kitty and half-block renderers,
//! pacing, the status row and the demo test pattern.
//!
//! The crate sees `frame`, `kitty` and `terminal` and owns no tty, no decoder
//! and no audio device. The binary wires those together.

pub mod clock;
pub mod demo;
pub mod halfblock;
pub mod layout;
pub mod pacer;
pub mod renderer;
pub mod report;
pub mod stats;
pub mod status;
pub mod visual;
pub mod writer;

pub use clock::Clock;
pub use halfblock::HalfBlockRenderer;
pub use layout::{Layout, LayoutOptions, Scale};
pub use pacer::{Decision, decide, frame_time};
pub use renderer::{ImageEncoding, KittyRenderer, Surface};
pub use stats::{RenderStats, Stats};
pub use status::Status;
pub use visual::{Mode as VisualMode, Visualizer};
pub use writer::ThreadedSurface;
