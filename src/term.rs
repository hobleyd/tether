//! The user's real terminal: raw mode, raw input, and what it can do.

use crate::screen::{RESET, Size, TermInfo};
use anyhow::Result;
use ratatui::crossterm::terminal::{disable_raw_mode, enable_raw_mode, size};
use std::io::{IsTerminal, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Raw mode for as long as this exists.
pub struct Raw(());

impl Raw {
    pub fn enter() -> Result<Raw> {
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            anyhow::bail!("tether needs a terminal (see `tether --help` for scripting commands)");
        }
        enable_raw_mode()?;
        Ok(Raw(()))
    }

    /// Run `f` with the terminal in its normal mode.
    pub fn suspended<T>(&self, f: impl FnOnce() -> T) -> Result<T> {
        disable_raw_mode()?;
        let r = f();
        enable_raw_mode()?;
        Ok(r)
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
    }
}

/// Leave the terminal usable if we crash.
pub fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = write(RESET);
        let _ = disable_raw_mode();
        default(info);
    }));
}

pub fn current_size() -> Size {
    let (cols, rows) = size().unwrap_or((80, 24));
    let (cols, rows) = if cols == 0 || rows == 0 { (80, 24) } else { (cols, rows) };
    Size { cols, rows }.clamped()
}

pub fn write(data: &[u8]) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    out.write_all(data)?;
    out.flush()
}

/// Wait for input on `fds`; returns which are ready.
fn poll<const N: usize>(fds: [i32; N], timeout: i32) -> [bool; N] {
    let mut p = fds.map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
    // SAFETY: `p` is a valid array of N entries.
    let n = unsafe { libc::poll(p.as_mut_ptr(), N as libc::nfds_t, timeout) };
    p.map(|p| n > 0 && p.revents != 0)
}

fn read_stdin(buf: &mut [u8]) -> isize {
    // SAFETY: the buffer is valid for its length.
    unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) }
}

/// Reads the terminal while a session is attached. Stops cleanly, so it never
/// swallows a key meant for the session list.
pub struct Input {
    pub rx: mpsc::UnboundedReceiver<Vec<u8>>,
    stop: Option<OwnedFd>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Input {
    pub fn start() -> Result<Input> {
        let mut fds = [0; 2];
        // SAFETY: `fds` has room for both descriptors, which are then owned here.
        let (wake, stop) = unsafe {
            if libc::pipe(fds.as_mut_ptr()) != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            for fd in fds {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let thread = std::thread::spawn(move || {
            let mut buf = [0; 16 * 1024];
            loop {
                let [input, stopped] = poll([0, wake.as_raw_fd()], -1);
                if stopped {
                    return;
                }
                if input {
                    match read_stdin(&mut buf) {
                        n if n > 0 => {
                            if tx.send(buf[..n as usize].to_vec()).is_err() {
                                return;
                            }
                        }
                        n if n < 0
                            && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
                        _ => return,
                    }
                }
            }
        });
        Ok(Input { rx, stop: Some(stop), thread: Some(thread) })
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        // Closing our end wakes the thread.
        self.stop.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Ask the terminal for its colours, version and keyboard protocol, so the
/// daemon can answer programs on its behalf. Needs raw mode.
pub fn probe() -> TermInfo {
    // Every terminal answers the last query, which marks the end.
    if write(b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b[>0q\x1b[?u\x1b[c").is_err() {
        return TermInfo::default();
    }
    let deadline = Instant::now() + Duration::from_millis(1000);
    let mut got = Vec::new();
    let mut buf = [0; 4096];
    while !answered(&got) {
        let left = deadline.saturating_duration_since(Instant::now()).as_millis() as i32;
        if left == 0 || !poll([0], left)[0] {
            break;
        }
        match read_stdin(&mut buf) {
            n if n > 0 => got.extend_from_slice(&buf[..n as usize]),
            _ => break,
        }
    }
    parse_probe(&got)
}

fn answered(b: &[u8]) -> bool {
    b.windows(3).enumerate().filter(|(_, w)| w == b"\x1b[?").any(|(i, _)| {
        let rest = &b[i + 3..];
        let end = rest.iter().position(|c| (0x40..0x7f).contains(c));
        end.is_some_and(|e| rest[e] == b'c')
    })
}

fn parse_probe(b: &[u8]) -> TermInfo {
    let text = String::from_utf8_lossy(b);
    let after = |start: &str| {
        let rest = &text[text.find(start)? + start.len()..];
        let end = rest.find(['\x07', '\x1b'])?;
        Some(rest[..end].to_owned())
    };
    let kitty = text.match_indices("\x1b[?").any(|(i, m)| {
        let rest = &text[i + m.len()..];
        rest.trim_start_matches(|c: char| c.is_ascii_digit()).starts_with('u')
    });
    TermInfo {
        fg: after("\x1b]10;"),
        bg: after("\x1b]11;"),
        version: after("\x1bP>|"),
        kitty_keyboard: kitty,
    }
    .sanitized()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_probe_replies() {
        let full =
            b"\x1b]10;rgb:ff/ff/ff\x1b\\\x1b]11;rgb:00/00/00\x07\x1bP>|ghostty 1.2\x1b\\\x1b[?0u\x1b[?62;22c";
        assert!(answered(full));
        assert!(!answered(&full[..full.len() - 1]));
        let t = parse_probe(full);
        assert_eq!(t.fg.as_deref(), Some("rgb:ff/ff/ff"));
        assert_eq!(t.bg.as_deref(), Some("rgb:00/00/00"));
        assert_eq!(t.version.as_deref(), Some("ghostty 1.2"));
        assert!(t.kitty_keyboard);
        assert!(!parse_probe(b"\x1b[?1;2c").kitty_keyboard);
    }
}
