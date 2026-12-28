//! What the terminal client shares with the Mac app: the list of servers, how
//! they are reached, and which sessions they have.

pub mod config;
pub mod manager;
pub mod nearby;
pub mod paths;
pub mod transport;

use tether_core::{proto, screen};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Variables describing the user's terminal and language. A client sends its own
/// with a new session.
pub const CLIENT_ENV: &[&str] =
    &["COLORTERM", "TERM_PROGRAM", "TERM_PROGRAM_VERSION", "LANG", "LC_ALL", "LC_CTYPE"];
