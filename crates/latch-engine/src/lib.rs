#[cfg(windows)]
pub mod aac;
#[cfg(windows)]
pub mod audio;
#[cfg(windows)]
pub mod auto_capture;
#[cfg(windows)]
pub mod capabilities;
pub mod capture_ring;
#[cfg(windows)]
pub mod control;
#[cfg(windows)]
pub mod convert;
pub mod diag;
#[cfg(windows)]
pub mod events;
#[cfg(windows)]
pub mod gpu;
#[cfg(windows)]
pub mod hdr;
pub mod hook_capture;
pub mod hook_policy;
pub mod hook_spike;
pub mod meters;
#[cfg(windows)]
pub mod mixer;
#[cfg(windows)]
pub mod monitor;
pub mod mux;
#[cfg(windows)]
pub mod nvenc;
pub mod output;
#[cfg(windows)]
pub mod overlay;
#[cfg(windows)]
mod p010;
pub mod profiles;
pub mod replay;
#[cfg(windows)]
pub mod screenshot;
#[cfg(windows)]
pub mod session;
#[cfg(windows)]
pub mod session_test;
#[cfg(windows)]
pub mod settings;
#[cfg(windows)]
pub mod spike;
pub mod stats;
#[cfg(windows)]
pub mod storage;
pub mod targets;
pub mod timeline;
#[cfg(windows)]
pub mod tray;
#[cfg(windows)]
pub mod vk_layer;
#[cfg(windows)]
pub mod wgc;
