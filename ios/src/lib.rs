//! tether for iPhone. The app's `main` calls `tether_main`; all else is Rust.

pub mod hosts;
pub mod keys;
#[cfg(target_os = "ios")]
mod nearby;
pub mod servers;
pub mod ssh;
#[cfg(target_os = "ios")]
mod ui;

pub use tether_core::{client, render};

/// What programs are told about this terminal.
pub fn term_info() -> tether_core::screen::TermInfo {
    render::term_info(concat!("tether-ios ", env!("CARGO_PKG_VERSION")))
}
