//! tether for the Mac desktop. It uses the same configuration, `ssh` and daemon
//! as the terminal client, and draws sessions itself.

pub mod input;
pub mod question;
pub mod rows;
#[cfg(target_os = "macos")]
mod ui;

#[cfg(target_os = "macos")]
pub use ui::run;
