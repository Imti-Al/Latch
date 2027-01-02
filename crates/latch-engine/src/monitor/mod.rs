//! The performance monitor and the status indicators over the game.

pub mod access;
pub mod dlss;
pub mod draw;
pub mod etw;
pub mod feed;
pub mod frames;
mod manager;
pub mod sample;
pub mod values;
pub mod window;

pub use manager::{
    capture, configure, foreground_changed, has_game, leave_game, refresh, start, stop,
};
