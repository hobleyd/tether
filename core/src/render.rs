//! Turns the screen into runs of text to draw, and touches into input.

use crate::screen::{Screen, TermInfo};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::vte::ansi::{Color, NamedColor};

pub type Rgb = (u8, u8, u8);

pub const FG: Rgb = (0xe4, 0xe4, 0xe8);
pub const BG: Rgb = (0x12, 0x13, 0x17);
const SELECTED: Rgb = (0x2f, 0x4f, 0x7f);
const ANSI: [Rgb; 16] = [
    (0x2a, 0x2c, 0x33),
    (0xf0, 0x6c, 0x75),
    (0x8c, 0xc5, 0x70),
    (0xe5, 0xc0, 0x7b),
    (0x6c, 0xae, 0xf5),
    (0xc6, 0x86, 0xe0),
    (0x56, 0xbf, 0xc9),
    (0xc8, 0xcc, 0xd4),
    (0x74, 0x7a, 0x88),
    (0xff, 0x8a, 0x92),
    (0xa8, 0xdf, 0x8e),
    (0xf5, 0xd7, 0x9a),
    (0x90, 0xc5, 0xff),
    (0xda, 0xa6, 0xf0),
    (0x7a, 0xd9, 0xe2),
    (0xff, 0xff, 0xff),
];

/// What programs are told about this terminal. `version` is its name and version.
pub fn term_info(version: &str) -> TermInfo {
    let x = |(r, g, b): Rgb| Some(format!("rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}"));
    TermInfo { fg: x(FG), bg: x(BG), version: Some(version.into()), kitty_keyboard: false }
}

/// Cells in one row that share a style.
#[derive(Clone, PartialEq, Debug)]
pub struct Run {
    pub row: usize,
    pub col: usize,
    pub cells: usize,
    pub text: String,
    pub fg: Rgb,
    /// `None` for the default background.
    pub bg: Option<Rgb>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
}

#[derive(Default)]
pub struct Frame {
    pub runs: Vec<Run>,
    /// Row, column and width of the cursor, if it is in view.
    pub cursor: Option<(usize, usize, usize)>,
}

/// A cell by grid line (negative in the scrollback) and column.
pub type At = (i32, usize);

pub fn frame(screen: &Screen, selection: Option<(At, At)>) -> Frame {
    let g = screen.grid();
    let shift = g.display_offset() as i32;
    let selection = selection.map(|(a, b)| (a.min(b), a.max(b)));
    let mut runs: Vec<Run> = vec![];
    for row in 0..g.screen_lines() {
        let line = Line(row as i32 - shift);
        let mut joinable = false;
        for col in 0..g.columns() {
            let cell = &g[line][Column(col)];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let at = (line.0, col);
            let mut run = style(cell, row, col);
            if selection.is_some_and(|(a, b)| a <= at && at <= b) {
                run.bg = Some(SELECTED);
            }
            // Only characters sure to be one cell wide in the font are drawn
            // together; others are placed one by one so columns stay aligned.
            let simple = cell.zerowidth().is_none() && matches!(cell.c, ' '..='~' | '\u{2500}'..='\u{259f}');
            match runs.last_mut() {
                Some(last) if joinable && simple && same_style(last, &run) => {
                    last.text.push_str(&run.text);
                    last.cells += 1;
                }
                _ => runs.push(run),
            }
            joinable = simple;
        }
    }
    runs.retain(|r| r.bg.is_some() || r.underline || r.strike || !r.text.trim().is_empty());

    let p = g.cursor.point;
    let row = p.line.0 + shift;
    let shown = screen.mode().contains(TermMode::SHOW_CURSOR) && row < g.screen_lines() as i32;
    let wide = g[p.line][p.column].flags.contains(Flags::WIDE_CHAR);
    Frame { runs, cursor: shown.then_some((row as usize, p.column.0, 1 + wide as usize)) }
}

fn same_style(a: &Run, b: &Run) -> bool {
    a.row == b.row
        && a.col + a.cells == b.col
        && (a.fg, a.bg, a.bold, a.italic, a.underline, a.strike)
            == (b.fg, b.bg, b.bold, b.italic, b.underline, b.strike)
}

fn style(c: &Cell, row: usize, col: usize) -> Run {
    let f = c.flags;
    let mut fg = colour(c.fg, f.contains(Flags::BOLD));
    let mut bg = (c.bg != Color::Named(NamedColor::Background)).then(|| colour(c.bg, false));
    if f.contains(Flags::DIM) {
        let b = bg.unwrap_or(BG);
        let mix = |a: u8, b: u8| ((a as u16 * 3 + b as u16 * 2) / 5) as u8;
        fg = (mix(fg.0, b.0), mix(fg.1, b.1), mix(fg.2, b.2));
    }
    if f.contains(Flags::INVERSE) {
        (fg, bg) = (bg.unwrap_or(BG), Some(fg));
    }
    let mut text = String::new();
    let blank = f.contains(Flags::HIDDEN) || c.c.is_control();
    text.push(if blank { ' ' } else { c.c });
    if !blank {
        text.extend(c.zerowidth().into_iter().flatten());
    }
    Run {
        row,
        col,
        cells: 1 + f.contains(Flags::WIDE_CHAR) as usize,
        text,
        fg,
        bg,
        bold: f.contains(Flags::BOLD),
        italic: f.contains(Flags::ITALIC),
        underline: f.intersects(Flags::ALL_UNDERLINES),
        strike: f.contains(Flags::STRIKEOUT),
    }
}

fn colour(c: Color, bold: bool) -> Rgb {
    match c {
        Color::Spec(c) => (c.r, c.g, c.b),
        Color::Indexed(n) => indexed(n),
        Color::Named(n) => match n as usize {
            n @ 0..8 if bold => ANSI[n + 8],
            n @ 0..16 => ANSI[n],
            _ if n == NamedColor::Background => BG,
            _ => FG,
        },
    }
}

fn indexed(n: u8) -> Rgb {
    match n {
        0..16 => ANSI[n as usize],
        16..232 => {
            let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            let n = n - 16;
            (level(n / 36), level(n / 6 % 6), level(n % 6))
        }
        _ => {
            let v = 8 + (n - 232) * 10;
            (v, v, v)
        }
    }
}

/// All of a line, as a selection.
pub fn whole_line(screen: &Screen, line: i32) -> (At, At) {
    ((line, 0), (line, screen.grid().columns() - 1))
}

/// The selected text, with soft-wrapped lines joined.
pub fn selected_text(screen: &Screen, a: At, b: At) -> String {
    let (a, b) = (a.min(b), a.max(b));
    let g = screen.grid();
    let mut out = String::new();
    for l in a.0.max(-(g.history_size() as i32))..=b.0.min(g.screen_lines() as i32 - 1) {
        let row = &g[Line(l)];
        let from = if l == a.0 { a.1 } else { 0 };
        let to = if l == b.0 { b.1.min(g.columns() - 1) } else { g.columns() - 1 };
        let start = out.len();
        for col in from..=to {
            let c = &row[Column(col)];
            if !c.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                out.push(c.c);
                out.extend(c.zerowidth().into_iter().flatten());
            }
        }
        if !row[Column(g.columns() - 1)].flags.contains(Flags::WRAPLINE) {
            out.truncate(start + out[start..].trim_end().len());
            if l != b.0 {
                out.push('\n');
            }
        }
    }
    out
}

/// The word around a cell, where a long press starts selecting.
pub fn word(screen: &Screen, at: At) -> (At, At) {
    let g = screen.grid();
    // The screen may have just become smaller.
    let at = (at.0.clamp(-(g.history_size() as i32), g.screen_lines() as i32 - 1), at.1);
    let row = &g[Line(at.0)];
    let part =
        |c: usize| !matches!(row[Column(c)].c, ' ' | '\t' | '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '│');
    let col = at.1.min(g.columns() - 1);
    if !part(col) {
        return ((at.0, col), (at.0, col));
    }
    let from = (0..=col).rev().take_while(|&c| part(c)).last().unwrap_or(col);
    let to = (col..g.columns()).take_while(|&c| part(c)).last().unwrap_or(col);
    ((at.0, from), (at.0, to))
}

/// Whether the program put its cursor on the word at a cell and highlighted it,
/// as Claude Code does for a double click in its prompt. Elsewhere in its
/// window it highlights the word but leaves the cursor alone.
pub fn selected_by_program(screen: &Screen, at: At) -> bool {
    let g = screen.grid();
    let cursor = g.cursor.point;
    let (from, to) = word(screen, at);
    if cursor.line.0 != from.0 || !(from.1..=to.1).contains(&cursor.column.0) {
        return false;
    }
    // The rest of the row tells a highlight from a prompt with a background.
    let row = &g[cursor.line];
    let bg = row[cursor.column].bg;
    bg != Color::Named(NamedColor::Background) && bg != row[Column(g.columns() - 1)].bg
}

const MOUSE: TermMode =
    TermMode::MOUSE_REPORT_CLICK.union(TermMode::MOUSE_MOTION).union(TermMode::MOUSE_DRAG);

/// Whether scrolling moves our scrollback rather than the program's view.
pub fn own_scrollback(mode: TermMode) -> bool {
    !mode.intersects(MOUSE | TermMode::ALT_SCREEN)
}

/// Scroll by `steps`, positive towards older output, at a cell. Returns what
/// to send if the program does its own scrolling.
pub fn scroll(screen: &mut Screen, steps: i32, (row, col): (usize, usize)) -> Vec<u8> {
    let mode = screen.mode();
    let n = steps.unsigned_abs() as usize;
    if mode.intersects(MOUSE) {
        return mouse(mode, if steps > 0 { 64 } else { 65 }, true, (row, col)).repeat(n);
    }
    if mode.contains(TermMode::ALT_SCREEN) {
        let key = if steps > 0 { crate::keys::Key::Up } else { crate::keys::Key::Down };
        return crate::keys::key(key, crate::keys::Mods::NONE, mode).repeat(n);
    }
    screen.scroll(Scroll::Delta(steps));
    vec![]
}

/// Whether the program wants mouse clicks for itself.
pub fn wants_mouse(mode: TermMode) -> bool {
    mode.intersects(MOUSE)
}

/// A tap as a mouse click, if the program wants clicks.
pub fn click(screen: &Screen, at: (usize, usize)) -> Vec<u8> {
    let mode = screen.mode();
    [left_button(mode, Button::Down, at), left_button(mode, Button::Up, at)].concat()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Button {
    Down,
    /// Moved to another cell while down.
    Drag,
    Up,
}

/// What the left mouse button sends, if the program wants to know.
pub fn left_button(mode: TermMode, b: Button, at: (usize, usize)) -> Vec<u8> {
    let wanted = match b {
        Button::Drag => TermMode::MOUSE_MOTION | TermMode::MOUSE_DRAG,
        _ => MOUSE,
    };
    if !mode.intersects(wanted) {
        return vec![];
    }
    mouse(mode, if b == Button::Drag { 32 } else { 0 }, b != Button::Up, at)
}

/// The web or mail address at a cell: a link the program made, or a plain URL.
pub fn link(screen: &Screen, at: At) -> Option<String> {
    let g = screen.grid();
    let shown = -(g.history_size() as i32)..g.screen_lines() as i32;
    if !shown.contains(&at.0) || at.1 >= g.columns() {
        return None;
    }
    // Programs choose these, so nothing but ordinary links may be opened.
    let safe = |u: &str| ["https://", "http://", "mailto:"].iter().any(|p| u.starts_with(p));
    if let Some(h) = g[Line(at.0)][Column(at.1)].hyperlink() {
        return Some(h.uri().to_owned()).filter(|u| safe(u));
    }
    // A long one continues on the next rows.
    let last = Column(g.columns() - 1);
    let wraps = |l: i32| g[Line(l)][last].flags.contains(Flags::WRAPLINE);
    let mut top = at.0;
    while top > shown.start && wraps(top - 1) {
        top -= 1;
    }
    let mut bottom = at.0;
    while bottom + 1 < shown.end && wraps(bottom) {
        bottom += 1;
    }
    let cells: Vec<char> =
        (top..=bottom).flat_map(|l| (0..g.columns()).map(move |c| g[Line(l)][Column(c)].c)).collect();
    let part = |c: char| !c.is_whitespace() && !c.is_control() && !"\"'`<>()[]{}│".contains(c);
    let here = (at.0 - top) as usize * g.columns() + at.1;
    let from = cells[..here + 1].iter().rposition(|&c| !part(c)).map_or(0, |i| i + 1);
    let to = cells[here..].iter().position(|&c| !part(c)).map_or(cells.len(), |i| here + i);
    if from > here {
        return None;
    }
    let word: String = cells[from..to].iter().collect();
    let start = word.find("http")?;
    let url = word[start..].trim_end_matches(['.', ',', ';', ':', '!', '?']);
    safe(url).then(|| url.to_owned())
}

fn mouse(mode: TermMode, button: u8, down: bool, (row, col): (usize, usize)) -> Vec<u8> {
    let (x, y) = (col + 1, row + 1);
    if mode.contains(TermMode::SGR_MOUSE) {
        return format!("\x1b[<{button};{x};{y}{}", if down { 'M' } else { 'm' }).into_bytes();
    }
    if x > 223 || y > 223 {
        return vec![];
    }
    let button = if down { button } else { 3 };
    vec![0x1b, b'[', b'M', 32 + button, 32 + x as u8, 32 + y as u8]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::Size;

    fn screen(s: &str) -> Screen {
        let mut v = Screen::new(Size { cols: 10, rows: 3 }, false);
        v.process(s.as_bytes(), &mut vec![]);
        v
    }

    #[test]
    fn runs_group_styles_and_keep_columns() {
        let f = frame(&screen("ab \x1b[1;31mcd\x1b[0m漢é\x1b[44m \x1b[0m"), None);
        let got: Vec<_> = f.runs.iter().map(|r| (r.col, r.cells, r.text.as_str())).collect();
        assert_eq!(got, [(0, 3, "ab "), (3, 2, "cd"), (5, 2, "漢"), (7, 1, "é"), (8, 1, " ")]);
        assert_eq!((f.runs[1].fg, f.runs[1].bold), (ANSI[9], true));
        assert_eq!(f.runs[4].bg, Some(ANSI[4]));
        assert_eq!(f.cursor, Some((0, 9, 1)));
        assert_eq!(frame(&screen("\x1b[?25l"), None).cursor, None);
    }

    #[test]
    fn inverse_uses_the_default_colours() {
        let f = frame(&screen("\x1b[7mx"), None);
        assert_eq!((f.runs[0].fg, f.runs[0].bg), (BG, Some(FG)));
        assert_eq!(indexed(231), (255, 255, 255));
        assert_eq!(indexed(255), (238, 238, 238));
    }

    #[test]
    fn selecting() {
        let s = screen("say 0123456789\r\nend  ");
        // "0123456789" wraps after six characters.
        assert_eq!(selected_text(&s, (0, 4), (1, 3)), "0123456789");
        assert_eq!(selected_text(&s, (2, 9), (1, 0)), "6789\nend");
        assert_eq!(word(&s, (0, 1)), ((0, 0), (0, 2)));
        assert_eq!(word(&s, (0, 3)), ((0, 3), (0, 3)));
        assert_eq!(word(&s, (40, 90)), ((2, 9), (2, 9)));
        assert_eq!(frame(&s, Some(((0, 1), (0, 0)))).runs[0].bg, Some(SELECTED));
    }

    #[test]
    fn a_word_the_program_selected() {
        let marked = "a \x1b[48;5;24mbcd\x1b[0m e";
        let on = |s: &str, at| selected_by_program(&screen(s), at);
        // The cursor is on the word, and either end of it was tapped.
        assert!(on(&format!("{marked}\x1b[1;4H"), (0, 2)));
        assert!(on(&format!("{marked}\x1b[1;4H"), (0, 4)));
        // The cursor stayed elsewhere: the word is not in the prompt.
        assert!(!on(marked, (0, 3)));
        assert!(!on(&format!("{marked}\x1b[2;4H"), (0, 3)));
        // Another word was tapped.
        assert!(!on(&format!("{marked}\x1b[1;4H"), (0, 0)));
        // Nothing is highlighted, or the whole row is, or it is a drawn cursor.
        assert!(!on("a bcd e\x1b[1;4H", (0, 3)));
        assert!(!on("\x1b[44ma bcd e   \x1b[1;4H", (0, 3)));
        assert!(!on("a b\x1b[7mc\x1b[0md e\x1b[1;4H", (0, 3)));
    }

    #[test]
    fn scrolling_goes_to_whoever_owns_the_history() {
        let mut s = screen("1\r\n2\r\n3\r\n4\r\n5");
        assert_eq!(scroll(&mut s, 1, (0, 0)), b"");
        assert_eq!(frame(&s, None).runs[0].text.trim(), "2");
        assert_eq!(frame(&s, None).cursor, None);
        scroll(&mut s, -5, (0, 0));
        assert_eq!(frame(&s, None).runs[0].text.trim(), "3");
        let mut s = screen("\x1b[?1049h");
        assert_eq!(scroll(&mut s, 2, (0, 0)), b"\x1b[A\x1b[A");
        let mut s = screen("\x1b[?1000h\x1b[?1006h");
        assert_eq!(scroll(&mut s, -1, (1, 2)), b"\x1b[<65;3;2M");
        assert_eq!(click(&s, (0, 0)), b"\x1b[<0;1;1M\x1b[<0;1;1m");
        assert_eq!(click(&screen(""), (0, 0)), b"");
        // Dragging is reported only to programs that asked for it.
        assert_eq!(left_button(s.mode(), Button::Drag, (1, 2)), b"");
        let s = screen("\x1b[?1002h\x1b[?1006h");
        assert_eq!(left_button(s.mode(), Button::Drag, (1, 2)), b"\x1b[<32;3;2M");
        assert_eq!(left_button(s.mode(), Button::Up, (1, 2)), b"\x1b[<0;3;2m");
    }

    #[test]
    fn links() {
        let s = screen("(http://a.b/cdef).");
        // It wraps after ten characters.
        for at in [(0, 1), (0, 9), (1, 5)] {
            assert_eq!(link(&s, at).as_deref(), Some("http://a.b/cdef"), "{at:?}");
        }
        for at in [(0, 0), (1, 6), (2, 0), (9, 0), (0, 99)] {
            assert_eq!(link(&s, at), None, "{at:?}");
        }
        let osc = |u: &str| screen(&format!("\x1b]8;;{u}\x1b\\here\x1b]8;;\x1b\\"));
        assert_eq!(link(&osc("https://x.y"), (0, 2)).as_deref(), Some("https://x.y"));
        assert_eq!(link(&osc("file:///etc/passwd"), (0, 2)), None);
    }
}
