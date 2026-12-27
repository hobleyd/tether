//! What keys and pasted text send to a terminal.

use alacritty_terminal::term::TermMode;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Key {
    Enter,
    /// A line break inside a prompt, rather than submitting it.
    Newline,
    Tab,
    Esc,
    Backspace,
    Delete,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    /// F1 to F12.
    F(u8),
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Mods {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
}

impl Mods {
    pub const NONE: Mods = Mods { shift: false, alt: false, ctrl: false };
    pub const SHIFT: Mods = Mods { shift: true, ..Mods::NONE };

    pub fn or(self, o: Mods) -> Mods {
        Mods { shift: self.shift || o.shift, alt: self.alt || o.alt, ctrl: self.ctrl || o.ctrl }
    }
    /// xterm's parameter: 1 plus a bit for each modifier.
    fn param(self) -> u8 {
        1 + self.shift as u8 + 2 * self.alt as u8 + 4 * self.ctrl as u8
    }
}

pub fn key(k: Key, m: Mods, mode: TermMode) -> Vec<u8> {
    let cursor = |c: char| {
        if m != Mods::NONE {
            format!("\x1b[1;{}{c}", m.param())
        } else if mode.contains(TermMode::APP_CURSOR) {
            format!("\x1bO{c}")
        } else {
            format!("\x1b[{c}")
        }
        .into_bytes()
    };
    let tilde = |n: u8| {
        if m == Mods::NONE { format!("\x1b[{n}~") } else { format!("\x1b[{n};{}~", m.param()) }.into_bytes()
    };
    let plain = |s: &[u8]| {
        let mut out = if m.alt { vec![0x1b] } else { vec![] };
        out.extend_from_slice(s);
        out
    };
    match k {
        Key::Enter if m.shift && !m.alt => b"\x1b\r".to_vec(),
        Key::Enter => plain(b"\r"),
        // Alt-Enter: Claude Code and most line editors insert a line break.
        Key::Newline => b"\x1b\r".to_vec(),
        Key::Tab if m.shift => b"\x1b[Z".to_vec(),
        Key::Tab => plain(b"\t"),
        Key::Esc => plain(b"\x1b"),
        Key::Backspace if m.ctrl => plain(b"\x17"),
        Key::Backspace => plain(b"\x7f"),
        Key::Delete => tilde(3),
        Key::PageUp => tilde(5),
        Key::PageDown => tilde(6),
        Key::Up => cursor('A'),
        Key::Down => cursor('B'),
        Key::Right => cursor('C'),
        Key::Left => cursor('D'),
        Key::Home => cursor('H'),
        Key::End => cursor('F'),
        Key::F(n @ 1..=4) => {
            let c = (b'P' + n - 1) as char;
            if m == Mods::NONE { format!("\x1bO{c}") } else { format!("\x1b[1;{}{c}", m.param()) }
                .into_bytes()
        }
        // The numbers have gaps, for keys that old terminals had.
        Key::F(5) => tilde(15),
        Key::F(n @ 6..=10) => tilde(n + 11),
        Key::F(n @ 11..=12) => tilde(n + 12),
        Key::F(_) => vec![],
    }
}

/// Text from the system keyboard. Its Return key arrives as a line feed.
pub fn text(s: &str, m: Mods) -> Vec<u8> {
    let mut out = vec![];
    for c in s.chars() {
        if m.alt {
            out.push(0x1b);
        }
        match c {
            '\n' => out.push(b'\r'),
            _ => match control(c).filter(|_| m.ctrl) {
                Some(b) => out.push(b),
                None => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
            },
        }
    }
    out
}

/// The byte for Ctrl and a character. Case is ignored: on a touch keyboard a
/// capital usually means shift was left on.
fn control(c: char) -> Option<u8> {
    Some(match c.to_ascii_uppercase() {
        c @ '@'..='_' => c as u8 - b'@',
        ' ' | '2' => 0,
        '3' => 0x1b,
        '4' => 0x1c,
        '5' => 0x1d,
        '6' => 0x1e,
        '7' | '/' | '-' => 0x1f,
        '8' | '?' => 0x7f,
        _ => return None,
    })
}

/// Pasted or composed text. Control characters are dropped so that a paste can
/// neither end the bracket early nor press keys.
pub fn paste(s: &str, mode: TermMode) -> Vec<u8> {
    let text = s.replace("\r\n", "\n");
    let text: String = text
        .chars()
        .filter(|&c| !c.is_control() || matches!(c, '\n' | '\r' | '\t'))
        .map(|c| if c == '\n' { '\r' } else { c })
        .collect();
    if mode.contains(TermMode::BRACKETED_PASTE) {
        format!("\x1b[200~{text}\x1b[201~").into_bytes()
    } else {
        text.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CTRL: Mods = Mods { ctrl: true, ..Mods::NONE };
    const ALT: Mods = Mods { alt: true, ..Mods::NONE };

    #[test]
    fn soft_keyboard_text() {
        assert_eq!(text("ls\n", Mods::NONE), b"ls\r");
        assert_eq!(text("é", Mods::NONE), "é".as_bytes());
        assert_eq!(text("c", CTRL), b"\x03");
        assert_eq!(text("C", CTRL), b"\x03");
        assert_eq!(text("\\", CTRL), b"\x1c");
        assert_eq!(text(" ", CTRL), b"\0");
        assert_eq!(text("b", ALT), b"\x1bb");
        assert_eq!(text("é", CTRL), "é".as_bytes());
    }

    #[test]
    fn special_keys_follow_the_programs_mode() {
        let none = TermMode::empty();
        assert_eq!(key(Key::Up, Mods::NONE, none), b"\x1b[A");
        assert_eq!(key(Key::Up, Mods::NONE, TermMode::APP_CURSOR), b"\x1bOA");
        assert_eq!(key(Key::Left, CTRL, TermMode::APP_CURSOR), b"\x1b[1;5D");
        assert_eq!(key(Key::Tab, Mods::SHIFT, none), b"\x1b[Z");
        assert_eq!(key(Key::Enter, Mods::NONE, none), b"\r");
        assert_eq!(key(Key::Newline, Mods::NONE, none), b"\x1b\r");
        assert_eq!(key(Key::PageUp, Mods::NONE, none), b"\x1b[5~");
        assert_eq!(key(Key::Backspace, ALT, none), b"\x1b\x7f");
        assert_eq!(key(Key::F(1), Mods::NONE, none), b"\x1bOP");
        assert_eq!(key(Key::F(4), Mods::SHIFT, none), b"\x1b[1;2S");
        let tildes = [5, 6, 10, 11, 12].map(|n| String::from_utf8(key(Key::F(n), Mods::NONE, none)).unwrap());
        assert_eq!(tildes, ["\x1b[15~", "\x1b[17~", "\x1b[21~", "\x1b[23~", "\x1b[24~"]);
    }

    #[test]
    fn a_paste_cannot_escape_its_brackets() {
        assert_eq!(paste("a\r\nb", TermMode::empty()), b"a\rb");
        assert_eq!(paste("a\x1b[201~\x03rm\n", TermMode::BRACKETED_PASTE), b"\x1b[200~a[201~rm\r\x1b[201~");
    }
}
