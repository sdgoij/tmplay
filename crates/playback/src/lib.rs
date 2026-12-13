//! The playback core both of tmplay's surfaces share.
//!
//! A terminal and a window present the same player differently, but the rules
//! behind a key are the same on either: what "seek" means, how far a step
//! moves, how a volume change clamps. This crate owns that vocabulary so each
//! front end keeps only its own key map and its own drawing.
//!
//! It starts with the action vocabulary and the pure rules that read it. The
//! playback loop, the audio feed and the queue join it as the milestone that
//! gives them a second caller lands them.

pub mod action;
pub mod queue;

pub use action::{Action, LONG_SEEK_STEP, SEEK_STEP, SHORT_SEEK_STEP, VOLUME_STEP, clamp_position, stepped_volume};
pub use queue::{Departure, Error, Options, Queue, advance, item_label, queue, shuffle, starts_new_cycle};
