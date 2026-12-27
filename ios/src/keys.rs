//! What a touch keyboard sends to a terminal, and the row of keys above it.

use tether_core::alacritty_terminal::term::TermMode;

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

/// A modifier key that is tapped, not held: once for the next key, twice
/// quickly to lock it, and again to let go.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum Latch {
    #[default]
    Off,
    Once,
    Locked,
}

impl Latch {
    pub fn tap(self, quickly: bool) -> Latch {
        match self {
            Latch::Off => Latch::Once,
            Latch::Once if quickly => Latch::Locked,
            _ => Latch::Off,
        }
    }
    pub fn on(self) -> bool {
        self != Latch::Off
    }
    /// After a key used it.
    pub fn used(self) -> Latch {
        if self == Latch::Once { Latch::Off } else { self }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    Press(Key, Mods),
    Text(&'static str),
    /// Ctrl and a letter, in one tap.
    Ctrl(char),
    LatchCtrl,
    LatchAlt,
    Paste,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BarKey {
    pub label: &'static str,
    /// For VoiceOver.
    pub name: &'static str,
    pub action: Action,
}

impl BarKey {
    /// Whether holding it down repeats, as on a hardware keyboard.
    pub fn repeats(&self) -> bool {
        use Key::*;
        matches!(self.action, Action::Press(Up | Down | Left | Right | PageUp | PageDown | Delete, _))
    }
}

const fn k(label: &'static str, name: &'static str, action: Action) -> BarKey {
    BarKey { label, name, action }
}

/// The keys iOS lacks, most needed first: about eight fit before scrolling.
/// Claude Code wants different ones within reach than a shell does.
pub fn bar(claude: bool) -> Vec<BarKey> {
    use Action::*;
    const ESC: BarKey = k("esc", "Escape", Press(Key::Esc, Mods::NONE));
    const TAB: BarKey = k("tab", "Tab", Press(Key::Tab, Mods::NONE));
    const MODE: BarKey = k("⇧tab", "Shift Tab", Press(Key::Tab, Mods::SHIFT));
    const CTRL: BarKey = k("ctrl", "Control", LatchCtrl);
    const ALT: BarKey = k("alt", "Alt", LatchAlt);
    const UP: BarKey = k("↑", "Up", Press(Key::Up, Mods::NONE));
    const DOWN: BarKey = k("↓", "Down", Press(Key::Down, Mods::NONE));
    const LEFT: BarKey = k("←", "Left", Press(Key::Left, Mods::NONE));
    const RIGHT: BarKey = k("→", "Right", Press(Key::Right, Mods::NONE));
    const STOP: BarKey = k("^C", "Control C", Ctrl('c'));
    const LINE: BarKey = k("⇧⏎", "New line", Press(Key::Newline, Mods::NONE));
    const PASTE: BarKey = k("paste", "Paste", Paste);
    const SLASH: BarKey = k("/", "Slash", Text("/"));
    const PIPE: BarKey = k("|", "Pipe", Text("|"));
    const TILDE: BarKey = k("~", "Tilde", Text("~"));
    const DASH: BarKey = k("-", "Dash", Text("-"));
    const TICK: BarKey = k("`", "Backtick", Text("`"));
    const PGUP: BarKey = k("pgup", "Page up", Press(Key::PageUp, Mods::NONE));
    const PGDN: BarKey = k("pgdn", "Page down", Press(Key::PageDown, Mods::NONE));
    const HOME: BarKey = k("home", "Home", Press(Key::Home, Mods::NONE));
    const END: BarKey = k("end", "End", Press(Key::End, Mods::NONE));
    const DEL: BarKey = k("del", "Forward delete", Press(Key::Delete, Mods::NONE));
    const EOF: BarKey = k("^D", "Control D", Ctrl('d'));
    const SEARCH: BarKey = k("^R", "Control R", Ctrl('r'));
    const SUSPEND: BarKey = k("^Z", "Control Z", Ctrl('z'));
    const CLEAR: BarKey = k("^L", "Control L", Ctrl('l'));
    const DETAIL: BarKey = k("^O", "Control O", Ctrl('o'));
    const AT: BarKey = k("@", "At", Text("@"));
    const BANG: BarKey = k("!", "Exclamation mark", Text("!"));
    if claude {
        vec![
            ESC, MODE, UP, DOWN, LINE, STOP, SLASH, CTRL, TAB, LEFT, RIGHT, PASTE, AT, BANG, DETAIL, SEARCH,
            ALT, PIPE, TILDE, DASH, TICK, PGUP, PGDN, HOME, END, DEL, EOF, SUSPEND, CLEAR,
        ]
    } else {
        vec![
            ESC, CTRL, TAB, UP, DOWN, LEFT, RIGHT, STOP, SLASH, PIPE, DASH, TILDE, PASTE, SEARCH, EOF,
            SUSPEND, CLEAR, ALT, TICK, AT, BANG, HOME, END, PGUP, PGDN, DEL, MODE, LINE, DETAIL,
        ]
    }
}

/// Whether a session is running Claude Code, from its command and window title.
pub fn is_claude(command: &str, title: &str) -> bool {
    let program = command.split_whitespace().next().unwrap_or_default();
    program.rsplit('/').next() == Some("claude") || title.to_lowercase().contains("claude")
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
    }

    #[test]
    fn a_paste_cannot_escape_its_brackets() {
        assert_eq!(paste("a\r\nb", TermMode::empty()), b"a\rb");
        assert_eq!(paste("a\x1b[201~\x03rm\n", TermMode::BRACKETED_PASTE), b"\x1b[200~a[201~rm\r\x1b[201~");
    }

    #[test]
    fn latches() {
        assert_eq!(Latch::Off.tap(false), Latch::Once);
        assert_eq!(Latch::Once.used(), Latch::Off);
        assert_eq!(Latch::Once.tap(false), Latch::Off);
        assert_eq!(Latch::Once.tap(true), Latch::Locked);
        assert_eq!(Latch::Locked.used(), Latch::Locked);
        assert_eq!(Latch::Locked.tap(true), Latch::Off);
    }

    #[test]
    fn both_bars_offer_the_same_keys() {
        let names = |c| {
            let mut n: Vec<_> = bar(c).iter().map(|k| k.name).collect();
            n.sort();
            n
        };
        assert_eq!(names(true), names(false));
        assert!(is_claude("claude --resume", ""));
        assert!(is_claude("/opt/bin/claude", ""));
        assert!(is_claude("", "✳ Claude Code"));
        assert!(!is_claude("vim claude.md", ""));
    }
}
