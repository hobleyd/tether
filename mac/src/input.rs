//! What a key press on a Mac keyboard sends.

use tether_core::alacritty_terminal::term::TermMode;
use tether_core::keys::{Key, Mods, key, text};

pub struct Press<'a> {
    /// The key's position, whatever the layout (`kVK_…` in Carbon's Events.h).
    pub code: u16,
    pub mods: Mods,
    pub command: bool,
    /// What it types, and what it would type without Control and Option.
    pub characters: &'a str,
    pub plain: &'a str,
}

fn special(code: u16) -> Option<Key> {
    Some(match code {
        36 | 76 => Key::Enter,
        48 => Key::Tab,
        51 => Key::Backspace,
        53 => Key::Esc,
        115 => Key::Home,
        116 => Key::PageUp,
        117 => Key::Delete,
        119 => Key::End,
        121 => Key::PageDown,
        123 => Key::Left,
        124 => Key::Right,
        125 => Key::Down,
        126 => Key::Up,
        122 => Key::F(1),
        120 => Key::F(2),
        99 => Key::F(3),
        118 => Key::F(4),
        96 => Key::F(5),
        97 => Key::F(6),
        98 => Key::F(7),
        100 => Key::F(8),
        101 => Key::F(9),
        109 => Key::F(10),
        103 => Key::F(11),
        111 => Key::F(12),
        _ => return None,
    })
}

/// `None` leaves the key to the system, which knows about dead keys, input
/// methods and menus.
pub fn press(p: &Press, option_is_meta: bool, mode: TermMode) -> Option<Vec<u8>> {
    let special = special(p.code);
    if p.command {
        // As these work in Mac text fields, in the form line editors know.
        return match special? {
            Key::Left => Some(b"\x01".to_vec()),
            Key::Right => Some(b"\x05".to_vec()),
            Key::Backspace => Some(b"\x15".to_vec()),
            _ => None,
        };
    }
    let alt = Mods { alt: true, ..Mods::NONE };
    match special {
        // By word, as Terminal does it: shells do not know the xterm sequences.
        Some(Key::Left) if p.mods == alt => return Some(b"\x1bb".to_vec()),
        Some(Key::Right) if p.mods == alt => return Some(b"\x1bf".to_vec()),
        Some(k) => return Some(key(k, p.mods, mode)),
        None => {}
    }
    let m = Mods { shift: false, ..p.mods };
    if m.ctrl {
        // On a layout without Latin letters, only `characters` has the control code.
        let s = if p.plain.is_ascii() { p.plain } else { p.characters };
        return Some(text(s, m)).filter(|b| !b.is_empty());
    }
    (m.alt && option_is_meta && !p.plain.is_empty()).then(|| text(p.plain, m))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Mods = Mods::NONE;
    const CTRL: Mods = Mods { ctrl: true, ..NONE };
    const ALT: Mods = Mods { alt: true, ..NONE };

    fn send(code: u16, mods: Mods, characters: &str, plain: &str, meta: bool) -> Option<Vec<u8>> {
        press(&Press { code, mods, command: false, characters, plain }, meta, TermMode::empty())
    }

    #[test]
    fn typing_is_left_to_the_system() {
        assert_eq!(send(0, NONE, "a", "a", false), None);
        // Option-e starts an accent unless it is Meta.
        assert_eq!(send(14, ALT, "", "e", false), None);
        assert_eq!(send(14, ALT, "", "e", true).unwrap(), b"\x1be");
    }

    #[test]
    fn control() {
        assert_eq!(send(8, CTRL, "\x03", "c", false).unwrap(), b"\x03");
        // Russian layout.
        assert_eq!(send(8, CTRL, "\x03", "с", false).unwrap(), b"\x03");
        assert_eq!(send(42, CTRL, "\x1c", "\\", false).unwrap(), b"\x1c");
        assert_eq!(send(49, CTRL, "\0", " ", false).unwrap(), b"\0");
    }

    #[test]
    fn special_keys() {
        assert_eq!(send(36, NONE, "\r", "\r", false).unwrap(), b"\r");
        assert_eq!(send(36, Mods::SHIFT, "\r", "\r", false).unwrap(), b"\x1b\r");
        assert_eq!(send(123, NONE, "", "", false).unwrap(), b"\x1b[D");
        assert_eq!(send(123, ALT, "", "", false).unwrap(), b"\x1bb");
        assert_eq!(send(126, ALT, "", "", false).unwrap(), b"\x1b[1;3A");
        assert_eq!(send(96, NONE, "", "", false).unwrap(), b"\x1b[15~");
        let command = |code| {
            let p = Press { code, mods: NONE, command: true, characters: "", plain: "" };
            press(&p, false, TermMode::empty())
        };
        assert_eq!(command(51).unwrap(), b"\x15");
        assert_eq!(command(8), None);
    }
}
