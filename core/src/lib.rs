//! What every tether client and the daemon agree on: the wire protocol and how
//! program output becomes a screen.

pub mod proto;
pub mod screen;
mod tokenizer;

pub use alacritty_terminal;
