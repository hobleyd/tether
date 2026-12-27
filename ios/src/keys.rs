//! The row of keys above the touch keyboard.

pub use tether_core::keys::*;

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
            ESC, UP, DOWN, LEFT, RIGHT, SLASH, MODE, LINE, STOP, CTRL, TAB, PASTE, AT, BANG, DETAIL, SEARCH,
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
