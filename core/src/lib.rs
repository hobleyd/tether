//! What every tether client and the daemon agree on: the wire protocol and how
//! program output becomes a screen. Also what the graphical clients share: an
//! attached session, its appearance, and what keys send.

pub mod client;
pub mod keys;
pub mod nearby;
pub mod proto;
pub mod render;
pub mod screen;
mod tokenizer;

pub use alacritty_terminal;
