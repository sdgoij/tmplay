//! Composition for the player: layout, the kitty renderer, pacing and the demo
//! test pattern.
//!
//! The crate sees `frame`, `kitty` and `terminal` and owns no tty, no decoder
//! and no audio device. The binary wires those together.

pub mod clock;
pub mod demo;
pub mod layout;
pub mod pacer;
pub mod renderer;
pub mod status;

pub use clock::Clock;
pub use layout::{Layout, LayoutOptions, Scale};
pub use pacer::{Decision, decide, frame_time};
pub use renderer::KittyRenderer;
pub use status::Status;
