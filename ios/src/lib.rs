//! tether for iPhone. The app's `main` calls `tether_main`; all else is Rust.

pub mod client;
pub mod hosts;
pub mod keys;
pub mod render;
pub mod servers;
pub mod ssh;
#[cfg(target_os = "ios")]
mod ui;
