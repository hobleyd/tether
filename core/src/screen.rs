//! Terminal state tracking shared by the daemon and the client.
//!
//! `Screen::process` runs program output through an emulator and returns what
//! should reach a real terminal. Queries (cursor position, device attributes,
//! colours, ...) are answered here and removed from the stream: if they reached
//! the client's terminal, its replies would arrive late or twice after a
//! reconnect and be typed into the program.
//!
//! `Screen::snapshot` turns the state back into bytes that rebuild it, including
//! scrollback, on a freshly reset terminal.

use crate::tokenizer::{Token, Tokenizer};
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Cursor, Dimensions, Grid, Scroll};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, NamedColor, Processor, StdSyncHandler};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::sync::{Arc, Mutex};

pub const SCROLLBACK: usize = 10_000;
const KITTY_DEPTH: usize = 32;

/// Returns any terminal to a known state, whatever a program left behind.
pub const RESET: &[u8] = b"\x1b[<99u\x1b[?1049l\x1b[<99u\x1b[>4;0m\x1b[0m\x1b[r\x1b[?6l\x1b[?7h\x1b[4l\
\x1b(B\x1b)B\x0f\x1b>\x1b[?1l\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1004l\x1b[?1005l\x1b[?1006l\
\x1b[?1015l\x1b[?1016l\x1b[?2004l\x1b[?2026l\x1b[?2031l\x1b[?25h\x1b[0 q\x1b]8;;\x1b\\\
\x1b]104\x1b\\\x1b]110\x1b\\\x1b]111\x1b\\\x1b]112\x1b\\";

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

impl Size {
    pub fn clamped(self) -> Size {
        Size { cols: self.cols.clamp(2, 1000), rows: self.rows.clamp(1, 1000) }
    }
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows as usize
    }
    fn screen_lines(&self) -> usize {
        self.rows as usize
    }
    fn columns(&self) -> usize {
        self.cols as usize
    }
}

/// What the user's real terminal told us about itself.
#[derive(Clone, Default, PartialEq, Debug, Serialize, Deserialize)]
pub struct TermInfo {
    /// `rgb:rrrr/gggg/bbbb`
    pub fg: Option<String>,
    pub bg: Option<String>,
    pub version: Option<String>,
    pub kitty_keyboard: bool,
}

impl TermInfo {
    /// Values are echoed into a program's input, so only allow harmless ones.
    pub fn sanitized(self) -> TermInfo {
        let ok = |s: &String| s.len() <= 100 && s.bytes().all(|b| (0x20..0x7f).contains(&b));
        TermInfo {
            fg: self.fg.filter(ok),
            bg: self.bg.filter(ok),
            version: self.version.filter(ok),
            kitty_keyboard: self.kitty_keyboard,
        }
    }
}

#[derive(Clone, Default)]
struct Replies(Arc<Mutex<String>>);

impl EventListener for Replies {
    fn send_event(&self, event: Event) {
        if let Event::PtyWrite(s) = event {
            self.0.lock().unwrap().push_str(&s);
        }
    }
}

/// The most rows below the cursor that are taken for a footer.
const FOOTER_ROWS: usize = 6;

/// State the emulator does not expose, recorded as sequences pass by.
#[derive(Default)]
struct Tracked {
    modes: BTreeMap<u16, bool>,
    margins: Option<(u16, u16)>,
    cursor_style: Option<Vec<u8>>,
    modify_other_keys: Option<Vec<u8>>,
    g0: Option<Vec<u8>>,
    g1: Option<Vec<u8>>,
    shift_out: bool,
    kitty_main: Vec<u32>,
    kitty_alt: Vec<u32>,
}

pub struct Screen {
    tokenizer: Tokenizer,
    inner: Inner,
}

struct Inner {
    term: Term<Replies>,
    parser: Processor<StdSyncHandler>,
    events: Replies,
    replies: Vec<u8>,
    tracked: Tracked,
    size: Size,
    info: TermInfo,
    title: String,
    attention: bool,
    clipboard: Option<String>,
    keep_titles: bool,
}

impl Screen {
    /// `keep_titles`: leave window-title sequences in the output.
    pub fn new(size: Size, keep_titles: bool) -> Self {
        let size = size.clamped();
        let events = Replies::default();
        let config = Config { scrolling_history: SCROLLBACK, ..Config::default() };
        Screen {
            tokenizer: Tokenizer::default(),
            inner: Inner {
                term: Term::new(config, &size, events.clone()),
                parser: Processor::new(),
                events,
                replies: vec![],
                tracked: Tracked::default(),
                size,
                info: TermInfo::default(),
                title: String::new(),
                attention: false,
                clipboard: None,
                keep_titles,
            },
        }
    }

    /// Interpret program output, appending what a terminal should see to `out`.
    pub fn process(&mut self, data: &[u8], out: &mut Vec<u8>) {
        let inner = &mut self.inner;
        self.tokenizer.feed(data, |t| inner.token(t, out));
    }

    pub fn resize(&mut self, size: Size) {
        let size = size.clamped();
        if size != self.inner.size {
            self.inner.size = size;
            self.inner.tracked.margins = None;
            self.inner.term.resize(size);
        }
    }

    pub fn size(&self) -> Size {
        self.inner.size
    }
    pub fn set_info(&mut self, info: TermInfo) {
        self.inner.info = info.sanitized();
    }
    pub fn title(&self) -> &str {
        &self.inner.title
    }
    /// The cells, for clients that draw the screen themselves.
    pub fn grid(&self) -> &Grid<Cell> {
        self.inner.term.grid()
    }
    /// Changes with the text there is to read, but not with colours, the cursor
    /// or what was shown and then erased. Nor with a footer below the line being
    /// typed on, where programs show clocks, limits and hints that change by
    /// themselves. Only comparable within a process.
    pub fn fingerprint(&self) -> u64 {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let g = self.grid();
        let mut h = DefaultHasher::new();
        g.history_size().hash(&mut h);
        let typing = g.cursor.point.line.0.max(0) as usize + 1;
        let footer = self.mode().contains(TermMode::SHOW_CURSOR) && g.screen_lines() <= typing + FOOTER_ROWS;
        for l in 0..if footer { typing } else { g.screen_lines() } {
            for c in 0..g.columns() {
                g[Line(l as i32)][Column(c)].c.hash(&mut h);
            }
        }
        h.finish()
    }
    pub fn mode(&self) -> TermMode {
        *self.inner.term.mode()
    }
    /// Move the view into the scrollback (positive) or back towards the end.
    pub fn scroll(&mut self, scroll: Scroll) {
        self.inner.term.scroll_display(scroll);
    }
    /// Replies the program is owed on its input.
    pub fn take_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.inner.replies)
    }
    /// Text a program copied to the clipboard since the last call. The daemon
    /// (`keep_titles`) only forwards it.
    pub fn take_clipboard(&mut self) -> Option<String> {
        self.inner.clipboard.take()
    }
    /// Whether a bell or notification fired since the last call.
    pub fn take_attention(&mut self) -> bool {
        std::mem::take(&mut self.inner.attention)
    }

    pub fn snapshot(&mut self) -> Vec<u8> {
        self.inner.snapshot()
    }

    /// Scrollback and main screen only, without any state a program set. Ends
    /// at the start of a new line.
    pub fn history(&mut self) -> Vec<u8> {
        self.inner.history()
    }

    /// Redraw one visible row and put the cursor back; used to remove overlays.
    pub fn repaint_row(&self, row: u16, out: &mut Vec<u8>) {
        let s = &self.inner;
        if row < s.size.rows {
            let _ = write!(out, "\x1b[{};1H\x1b[0m\x1b[2K", row + 1);
            let mut pen = Pen::default();
            pen.row(s.term.grid(), Line(row as i32), s.size.cols as usize, false, out);
            pen.finish(out);
        }
        s.restore_cursor(out);
    }

    /// Prepare for drawing at absolute positions without wrapping.
    pub fn begin_overlay(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(b"\x1b[?25l\x1b[?6l\x1b[?7l\x1b[4l\x1b(B\x0f\x1b[0m\x1b]8;;\x1b\\");
    }

    /// Undo `begin_overlay` without repainting.
    pub fn end_overlay(&self, out: &mut Vec<u8>) {
        self.inner.restore_cursor(out);
    }

    #[cfg(test)]
    fn dump(&self) -> Vec<Vec<Cell>> {
        let g = self.inner.term.grid();
        (-(g.history_size() as i32)..g.screen_lines() as i32)
            .map(|l| (0..g.columns()).map(|c| g[Line(l)][Column(c)].clone()).collect())
            .collect()
    }
}

struct Csi<'a> {
    prefix: u8,
    params: &'a [u8],
    inter: &'a [u8],
    last: u8,
}

impl<'a> Csi<'a> {
    fn parse(b: &'a [u8]) -> Option<Csi<'a>> {
        let (&last, body) = b.get(2..)?.split_last()?;
        if !(0x40..=0x7e).contains(&last) {
            return None;
        }
        let (prefix, body) = match body.first() {
            Some(&p @ b'<'..=b'?') => (p, &body[1..]),
            _ => (0, body),
        };
        let split = body.iter().position(|b| (0x20..0x30).contains(b)).unwrap_or(body.len());
        Some(Csi { prefix, params: &body[..split], inter: &body[split..], last })
    }
    fn nums(&self) -> Vec<u16> {
        self.params
            .split(|&b| b == b';')
            .map(|p| std::str::from_utf8(p).ok().and_then(|s| s.parse().ok()).unwrap_or(0))
            .collect()
    }
    fn num(&self, i: usize) -> u16 {
        self.nums().get(i).copied().unwrap_or(0)
    }
}

impl Inner {
    fn feed(&mut self, b: &[u8]) {
        self.parser.advance(&mut self.term, b);
        let mut events = self.events.0.lock().unwrap();
        if !events.is_empty() {
            self.replies.extend_from_slice(events.as_bytes());
            events.clear();
        }
    }

    fn token(&mut self, t: Token, out: &mut Vec<u8>) {
        match t {
            Token::Text(b) => {
                for &c in b {
                    match c {
                        0x07 => self.attention = true,
                        0x0e => self.tracked.shift_out = true,
                        0x0f => self.tracked.shift_out = false,
                        _ => {}
                    }
                }
                self.feed(b);
                // ENQ asks the terminal to answer back; never forward it.
                out.extend(b.iter().filter(|&&c| c != 0x05));
            }
            Token::Esc(b) => {
                match b {
                    b"\x1bZ" => return,
                    b"\x1bc" => {
                        self.tracked = Tracked::default();
                        self.title.clear();
                    }
                    [0x1b, b'(', _] => self.tracked.g0 = Some(b.to_vec()),
                    [0x1b, b')', _] => self.tracked.g1 = Some(b.to_vec()),
                    _ => {}
                }
                self.feed(b);
                out.extend_from_slice(b);
            }
            Token::Csi(b) => match Csi::parse(b) {
                Some(c) => self.csi(b, c, out),
                None => out.extend_from_slice(b),
            },
            Token::Str(b) => self.string(b, out),
        }
    }

    fn csi(&mut self, raw: &[u8], c: Csi, out: &mut Vec<u8>) {
        let mut pass = true;
        let mut feed = true;
        match (c.prefix, c.inter, c.last) {
            // Queries: answer, never forward.
            (0 | b'>', b"", b'c') | (0, b"", b'n') | (_, b"$", b'p') => pass = false,
            (b'=', b"", b'c') | (0, b"", b'x') | (b'?', b"", b'm' | b'S') => (pass, feed) = (false, false),
            (b'?', b"", b'n') => {
                (pass, feed) = (false, false);
                if c.num(0) == 6 {
                    let p = self.term.grid().cursor.point;
                    let _ = write!(self.replies, "\x1b[?{};{}R", p.line.0 + 1, p.column.0 + 1);
                }
            }
            (b'>', b"", b'q') => {
                (pass, feed) = (false, false);
                let v = self.info.version.as_deref().unwrap_or("tether");
                let _ = write!(self.replies, "\x1bP>|{v}\x1b\\");
            }
            (0, b"", b't') => match c.num(0) {
                18 => pass = false,
                11 | 13..=16 | 19..=21 => (pass, feed) = (false, false),
                22 | 23 => (pass, feed) = (self.keep_titles, false),
                _ => feed = false,
            },

            // Kitty keyboard protocol, tracked per screen.
            (b'?' | b'>' | b'<' | b'=', b"", b'u') => {
                feed = false;
                pass = self.kitty(&c);
            }

            // State the emulator does not expose.
            (b'>', b"", b'm') => {
                self.tracked.modify_other_keys = Some(raw.to_vec());
                feed = false;
            }
            (0, b" ", b'q') => self.tracked.cursor_style = Some(raw.to_vec()),
            (0, b"", b'r') => {
                let bottom = match c.num(1) {
                    0 => self.size.rows,
                    n => n.min(self.size.rows),
                };
                let top = c.num(0).max(1);
                let full = top == 1 && bottom == self.size.rows;
                if top < bottom {
                    self.tracked.margins = (!full).then_some((top, bottom));
                }
            }
            (0, b"!", b'p') => {
                self.tracked.margins = None;
                for m in [1, 6, 25] {
                    self.tracked.modes.remove(&m);
                }
            }
            (b'?', b"", b'h' | b'l') => {
                let on = c.last == b'h';
                match c.nums()[..] {
                    // Older ways to switch screens; the emulator knows only 1049.
                    [47 | 1047] => {
                        let seq: &[u8] = if on { b"\x1b[?1049h" } else { b"\x1b[?1049l" };
                        self.feed(seq);
                        out.extend_from_slice(seq);
                        return;
                    }
                    [3] => return,
                    // Frame markers: the emulator would buffer the frame.
                    [2026] => feed = false,
                    ref nums => {
                        for &n in nums {
                            if !matches!(n, 3 | 47 | 1047 | 1048 | 1049 | 2026) {
                                self.tracked.modes.insert(n, on);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        if feed {
            self.feed(raw);
        }
        if pass {
            out.extend_from_slice(raw);
        }
    }

    /// Returns whether to forward the sequence.
    fn kitty(&mut self, c: &Csi) -> bool {
        let alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        let t = &mut self.tracked;
        let stack = if alt { &mut t.kitty_alt } else { &mut t.kitty_main };
        let arg = c.num(0) as u32;
        match c.prefix {
            b'?' => {
                if self.info.kitty_keyboard {
                    let _ = write!(self.replies, "\x1b[?{}u", stack.last().unwrap_or(&0));
                }
                return false;
            }
            b'>' => {
                if stack.len() == KITTY_DEPTH {
                    stack.remove(0);
                }
                stack.push(arg);
            }
            b'<' => {
                let n = arg.max(1) as usize;
                stack.truncate(stack.len().saturating_sub(n));
            }
            _ => {
                if stack.is_empty() {
                    stack.push(0);
                }
                let top = stack.last_mut().unwrap();
                match c.num(1) {
                    2 => *top |= arg,
                    3 => *top &= !arg,
                    _ => *top = arg,
                }
            }
        }
        true
    }

    fn string(&mut self, raw: &[u8], out: &mut Vec<u8>) {
        let body = &raw[2..];
        let body = body.strip_suffix(b"\x1b\\").or_else(|| body.strip_suffix(b"\x07")).unwrap_or(body);
        match raw[1] {
            b']' => {
                let mut it = body.splitn(2, |&b| b == b';');
                let code = it.next().unwrap_or_default();
                let arg = it.next().unwrap_or_default();
                match code {
                    b"0" | b"1" | b"2" => {
                        if code != b"1" {
                            self.title = clean(&String::from_utf8_lossy(arg), 200);
                        }
                        if self.keep_titles {
                            out.extend_from_slice(raw);
                        }
                        return;
                    }
                    b"4" | b"5" | b"10" | b"11" | b"12" | b"13" | b"14" | b"17" | b"19"
                        if arg.split(|&b| b == b';').any(|p| p == b"?") =>
                    {
                        let colour = match code {
                            b"10" => &self.info.fg,
                            b"11" => &self.info.bg,
                            _ => &None,
                        };
                        if let Some(v) = colour {
                            let code = String::from_utf8_lossy(code);
                            let _ = write!(self.replies, "\x1b]{code};{v}\x1b\\");
                        }
                        return;
                    }
                    // Reading the user's clipboard is never allowed; writing is.
                    b"52" if arg.ends_with(b"?") => return,
                    b"52" if !self.keep_titles => self.clipboard = decode_clipboard(arg),
                    b"9" if !arg.starts_with(b"4;") => self.attention = true,
                    b"777" => self.attention = true,
                    b"99" => {
                        if arg.windows(3).any(|w| w == b"p=?") {
                            return;
                        }
                        self.attention = true;
                    }
                    b"8" => self.feed(raw),
                    _ => {}
                }
                out.extend_from_slice(raw);
            }
            b'P' if body.starts_with(b"$q") => {
                self.replies.extend_from_slice(b"\x1bP0$r\x1b\\");
            }
            b'P' if body.starts_with(b"+q") => {
                self.replies.extend_from_slice(b"\x1bP0+r\x1b\\");
            }
            b'_' if body.starts_with(b"G") && body.windows(3).any(|w| w == b"a=q") => {}
            _ => out.extend_from_slice(raw),
        }
    }

    /// Run `f` on the main screen while a program shows the alternate one. It is
    /// only reachable by swapping to it, and swapping back clears the other.
    fn with_main(&mut self, f: impl FnOnce(&Grid<Cell>)) {
        let saved = self.term.grid().clone();
        self.term.swap_alt();
        f(self.term.grid());
        self.term.swap_alt();
        *self.term.grid_mut() = saved;
    }

    fn history(&mut self) -> Vec<u8> {
        let mut out = vec![];
        let mut write = |g: &Grid<Cell>| {
            let bottom = g.screen_lines() as i32 - 1;
            let used = (0..=bottom).rev().find(|&l| occupied(g, Line(l), g.columns()) > 0);
            let empty = used.is_none() && g.history_size() == 0;
            if !empty {
                paint(g, used.unwrap_or(-1), &mut out);
                out.extend_from_slice(b"\r\n");
            }
        };
        if self.term.mode().contains(TermMode::ALT_SCREEN) {
            self.with_main(write);
        } else {
            write(self.term.grid());
        }
        out
    }

    fn snapshot(&mut self) -> Vec<u8> {
        let mut out = vec![];
        let alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        if alt {
            self.with_main(|g| {
                paint(g, g.screen_lines() as i32 - 1, &mut out);
                put_cursor(&g.cursor, 0, &mut out);
            });
            for f in &self.tracked.kitty_main {
                let _ = write!(out, "\x1b[>{f}u");
            }
            out.extend_from_slice(b"\x1b[?1049h\x1b[0m\x1b[H\x1b[2J");
        }
        let g = self.term.grid();
        paint(g, g.screen_lines() as i32 - 1, &mut out);
        let t = &self.tracked;
        for f in if alt { &t.kitty_alt } else { &t.kitty_main } {
            let _ = write!(out, "\x1b[>{f}u");
        }
        put_cursor(&g.saved_cursor, 0, &mut out);
        out.extend_from_slice(b"\x1b7");
        if let Some((top, bottom)) = t.margins {
            let _ = write!(out, "\x1b[{top};{bottom}r");
        }
        for (&m, &on) in &t.modes {
            let default_on = matches!(m, 7 | 25);
            if on != default_on && !matches!(m, 6 | 7 | 25) {
                let _ = write!(out, "\x1b[?{m}{}", if on { 'h' } else { 'l' });
            }
        }
        if self.term.mode().contains(TermMode::APP_KEYPAD) {
            out.extend_from_slice(b"\x1b=");
        }
        for s in [&t.cursor_style, &t.modify_other_keys].into_iter().flatten() {
            out.extend_from_slice(s);
        }
        let _ = write!(out, "\x1b]2;{}\x1b\\", self.title);
        self.restore_cursor(&mut out);
        out
    }

    fn restore_cursor(&self, out: &mut Vec<u8>) {
        let mode = self.term.mode();
        let t = &self.tracked;
        let g = self.term.grid();
        out.extend_from_slice(b"\x1b[?7h");
        let mut top = 0;
        if mode.contains(TermMode::ORIGIN) {
            out.extend_from_slice(b"\x1b[?6h");
            top = t.margins.map_or(0, |(top, _)| top as i32 - 1);
        }
        let c = &g.cursor;
        if c.input_needs_wrap {
            // Reprint the last cell so the terminal is also about to wrap.
            let row = &g[c.point.line];
            let mut col = c.point.column;
            if row[col].flags.contains(Flags::WIDE_CHAR_SPACER) && col.0 > 0 {
                col -= 1;
            }
            let _ = write!(out, "\x1b[{};{}H", c.point.line.0 - top + 1, col.0 + 1);
            let mut pen = Pen::default();
            pen.cell(&row[col], out);
            pen.finish(out);
            pen = Pen::default();
            pen.style(&c.template, out);
        } else {
            put_cursor(c, top, out);
        }
        if !mode.contains(TermMode::LINE_WRAP) {
            out.extend_from_slice(b"\x1b[?7l");
        }
        if mode.contains(TermMode::INSERT) {
            out.extend_from_slice(b"\x1b[4h");
        }
        for s in [&t.g0, &t.g1].into_iter().flatten() {
            out.extend_from_slice(s);
        }
        out.push(if t.shift_out { 0x0e } else { 0x0f });
        out.extend_from_slice(if mode.contains(TermMode::SHOW_CURSOR) { b"\x1b[?25h" } else { b"\x1b[?25l" });
    }
}

fn put_cursor(c: &Cursor<Cell>, top: i32, out: &mut Vec<u8>) {
    let _ = write!(out, "\x1b[{};{}H", c.point.line.0 - top + 1, c.point.column.0 + 1);
    Pen::default().style(&c.template, out);
}

/// Write scrollback and screen, up to line `last`, from the home position of an
/// empty terminal.
fn paint(g: &Grid<Cell>, last: i32, out: &mut Vec<u8>) {
    let cols = g.columns();
    let mut pen = Pen::default();
    out.extend_from_slice(b"\x1b[0m\x1b[H");
    for l in -(g.history_size() as i32)..=last {
        // Let soft-wrapped lines wrap by themselves so the terminal can
        // reflow and copy them as one line.
        let wraps = l < last
            && g[Line(l)][Column(cols - 1)].flags.contains(Flags::WRAPLINE)
            && occupied(g, Line(l + 1), cols) > 0;
        pen.row(g, Line(l), cols, wraps, out);
        if l < last && !wraps {
            // Reset first: a coloured background would fill the new line.
            pen.finish(out);
            out.extend_from_slice(b"\r\n");
        }
    }
    pen.finish(out);
}

fn occupied(g: &Grid<Cell>, line: Line, cols: usize) -> usize {
    let row = &g[line];
    (0..cols).rev().find(|&c| !is_blank(&row[Column(c)])).map_or(0, |c| c + 1)
}

fn is_blank(c: &Cell) -> bool {
    let visible = Flags::INVERSE | Flags::ALL_UNDERLINES | Flags::STRIKEOUT | Flags::WIDE_CHAR_SPACER;
    matches!(c.c, ' ' | '\t')
        && c.bg == Color::Named(NamedColor::Background)
        && !c.flags.intersects(visible)
        && c.extra.is_none()
}

/// Emits cells, writing style changes only when the style changes.
#[derive(Default)]
struct Pen {
    sgr: Vec<u8>,
    link: Option<(String, String)>,
}

impl Pen {
    fn row(&mut self, g: &Grid<Cell>, line: Line, cols: usize, full: bool, out: &mut Vec<u8>) {
        let end = if full { cols } else { occupied(g, line, cols) };
        let row = &g[line];
        for c in 0..end {
            self.cell(&row[Column(c)], out);
        }
    }

    fn cell(&mut self, c: &Cell, out: &mut Vec<u8>) {
        if c.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
            return;
        }
        self.style(c, out);
        let mut buf = [0; 4];
        let ch = if c.c.is_control() { ' ' } else { c.c };
        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        for z in c.zerowidth().into_iter().flatten() {
            out.extend_from_slice(z.encode_utf8(&mut buf).as_bytes());
        }
    }

    fn style(&mut self, c: &Cell, out: &mut Vec<u8>) {
        let sgr = sgr(c);
        if sgr != self.sgr {
            out.extend_from_slice(&sgr);
            self.sgr = sgr;
        }
        let link = c.hyperlink().map(|h| (h.id().to_owned(), h.uri().to_owned()));
        if link != self.link {
            match &link {
                Some((id, uri)) => {
                    let _ = write!(out, "\x1b]8;id={id};{uri}\x1b\\");
                }
                None => out.extend_from_slice(b"\x1b]8;;\x1b\\"),
            }
            self.link = link;
        }
    }

    fn finish(&mut self, out: &mut Vec<u8>) {
        out.extend_from_slice(b"\x1b[0m");
        if self.link.take().is_some() {
            out.extend_from_slice(b"\x1b]8;;\x1b\\");
        }
        self.sgr.clear();
    }
}

fn sgr(c: &Cell) -> Vec<u8> {
    let mut s = b"\x1b[0".to_vec();
    for (flag, code) in [
        (Flags::BOLD, ";1"),
        (Flags::DIM, ";2"),
        (Flags::ITALIC, ";3"),
        (Flags::UNDERLINE, ";4"),
        (Flags::DOUBLE_UNDERLINE, ";4:2"),
        (Flags::UNDERCURL, ";4:3"),
        (Flags::DOTTED_UNDERLINE, ";4:4"),
        (Flags::DASHED_UNDERLINE, ";4:5"),
        (Flags::INVERSE, ";7"),
        (Flags::HIDDEN, ";8"),
        (Flags::STRIKEOUT, ";9"),
    ] {
        if c.flags.contains(flag) {
            s.extend_from_slice(code.as_bytes());
        }
    }
    colour(c.fg, 30, &mut s);
    colour(c.bg, 40, &mut s);
    if let Some(u) = c.underline_color() {
        colour(u, 50, &mut s);
    }
    s.push(b'm');
    s
}

fn colour(c: Color, base: usize, s: &mut Vec<u8>) {
    let _ = match c {
        Color::Spec(c) => write!(s, ";{};2;{};{};{}", base + 8, c.r, c.g, c.b),
        Color::Indexed(i) => write!(s, ";{};5;{i}", base + 8),
        Color::Named(n) => match n as usize {
            i if base == 50 && i < 16 => write!(s, ";58;5;{i}"),
            i @ 0..8 => write!(s, ";{}", base + i),
            i @ 8..16 => write!(s, ";{}", base + 60 + i - 8),
            _ => Ok(()),
        },
    };
}

/// The text in an OSC 52 argument: `<clipboards>;<base64>`.
fn decode_clipboard(arg: &[u8]) -> Option<String> {
    let data = arg.splitn(2, |&b| b == b';').nth(1)?;
    let mut out = vec![];
    let (mut bits, mut have) = (0u32, 0);
    for &b in data {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        bits = bits << 6 | v as u32;
        have += 6;
        if have >= 8 {
            have -= 8;
            out.push((bits >> have) as u8);
        }
    }
    String::from_utf8(out).ok().filter(|s| !s.is_empty())
}

/// Make untrusted text safe to show on one line.
pub fn clean(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: Size = Size { cols: 20, rows: 6 };

    fn screen(data: &str) -> Screen {
        let mut s = Screen::new(SIZE, true);
        s.process(data.as_bytes(), &mut vec![]);
        s
    }

    type PlainCell = (char, Vec<u8>, Option<String>);

    /// Link ids without an explicit id are generated, so compare without them.
    fn plain(s: &Screen) -> Vec<Vec<PlainCell>> {
        let row =
            |r: Vec<Cell>| r.iter().map(|c| (c.c, sgr(c), c.hyperlink().map(|h| h.uri().into()))).collect();
        s.dump().into_iter().map(row).collect()
    }

    /// A snapshot replayed into a new terminal must give the same state, and
    /// both must then react identically to further output.
    fn round_trip(data: &str) {
        let mut a = screen(data);
        let snap = a.snapshot();
        let mut b = Screen::new(SIZE, true);
        b.process(&snap, &mut vec![]);
        let more = "X\x1b[?1049l\r\nafter\x1b8Y";
        for step in ["", more] {
            a.process(step.as_bytes(), &mut vec![]);
            b.process(step.as_bytes(), &mut vec![]);
            assert_eq!(plain(&a), plain(&b), "cells differ for {data:?} then {step:?}");
            let (ca, cb) = (&a.inner.term.grid().cursor, &b.inner.term.grid().cursor);
            assert_eq!(ca.point, cb.point, "cursor differs for {data:?} then {step:?}");
            assert_eq!(ca.input_needs_wrap, cb.input_needs_wrap);
            assert_eq!(sgr(&ca.template), sgr(&cb.template));
            assert_eq!(a.inner.term.mode(), b.inner.term.mode());
            assert_eq!(a.inner.tracked.kitty_main, b.inner.tracked.kitty_main);
            assert_eq!(a.inner.tracked.kitty_alt, b.inner.tracked.kitty_alt);
            assert_eq!(a.inner.title, b.inner.title);
        }
        assert!(b.take_replies().is_empty(), "a snapshot must not contain queries");
    }

    #[test]
    fn snapshots_rebuild_the_screen() {
        let scroll: String = (0..50).map(|i| format!("line {i}\r\n")).collect();
        round_trip("");
        round_trip("hello");
        round_trip(&scroll);
        round_trip("\x1b[1;31mred\x1b[0m \x1b[48;2;1;2;3mbg   \x1b[4:3;58;5;9mcurl");
        round_trip("this line is much longer than twenty columns and wraps");
        round_trip("exactly twenty chars");
        round_trip("日本語日本語日本語日本語 wide wrap é e\u{301}");
        round_trip("\x1b[44m\x1b[2J\x1b[3;3Hblue");
        round_trip("\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\ \x1b]2;my title\x07");
        round_trip("\x1b[2;4r\x1b[?6h\x1b[2;2Hin region");
        round_trip("\x1b[5;5H\x1b7\x1b[1;1Hsaved elsewhere");
        round_trip("\x1b(0lqk\x1b(B\x1b[?25l\x1b[?2004h\x1b[?1004h\x1b[?1000h\x1b[?1006h\x1b=");
        round_trip(&format!("{scroll}\x1b[>1u\x1b[?1049h\x1b[>5u\x1b[2;2Halt screen\x1b[?1h"));
    }

    #[test]
    fn history_keeps_text_but_no_program_state() {
        let text = |s: &Screen| -> Vec<String> {
            let row = |r: Vec<Cell>| r.iter().map(|c| c.c).collect::<String>().trim_end().to_owned();
            s.dump().into_iter().map(row).filter(|l| !l.is_empty()).collect()
        };
        let lines: String = (0..30).map(|i| format!("line {i}\r\n")).collect();
        for tail in ["$ ", "\x1b[?1049h\x1b[?1000h\x1b[?25lfull screen"] {
            let mut a = screen(&format!("{lines}{tail}"));
            let before = a.snapshot();
            let mut b = Screen::new(SIZE, true);
            b.process(&a.history(), &mut vec![]);
            assert_eq!(a.snapshot(), before, "history() changed the screen");
            assert_eq!(text(&b)[..30], (0..30).map(|i| format!("line {i}")).collect::<Vec<_>>());
            assert!(!text(&b).iter().any(|l| l.contains("full screen")));
            assert_eq!(b.inner.term.grid().cursor.point.column.0, 0);
            assert_eq!(b.inner.term.mode(), Screen::new(SIZE, true).inner.term.mode());
        }
        assert!(Screen::new(SIZE, true).history().is_empty());
    }

    #[test]
    fn repainting_a_row_removes_an_overlay() {
        for data in ["one\r\ntwo\x1b[6;1Hbottom \x1b[7mrow\x1b[0m\x1b[2;3H", "\x1b[6;1Hexactly twenty chars"]
        {
            let real = screen(data);
            let mut seen = screen(data);
            let mut out = vec![];
            real.begin_overlay(&mut out);
            out.extend_from_slice(b"\x1b[6;1H\x1b[2Koverlay text that is far too long to fit");
            real.repaint_row(5, &mut out);
            seen.process(&out, &mut vec![]);
            assert_eq!(plain(&real), plain(&seen));
            let (a, b) = (&real.inner.term.grid().cursor, &seen.inner.term.grid().cursor);
            assert_eq!((a.point, a.input_needs_wrap), (b.point, b.input_needs_wrap));
        }
    }

    #[test]
    fn programs_can_copy_but_not_read() {
        let mut s = Screen::new(Size { cols: 20, rows: 5 }, false);
        s.process("\x1b]52;c;aMOpbGxv\x07\x1b]52;c;?\x07".as_bytes(), &mut vec![]);
        assert_eq!(s.take_clipboard().as_deref(), Some("h\u{e9}llo"));
        assert_eq!(s.take_clipboard(), None);
        assert!(s.take_replies().is_empty());
    }

    #[test]
    fn queries_are_answered_once_and_not_forwarded() {
        let mut s = Screen::new(SIZE, true);
        s.set_info(TermInfo {
            bg: Some("rgb:0000/0000/0000".into()),
            version: Some("ghostty 1.2".into()),
            kitty_keyboard: true,
            ..Default::default()
        });
        let mut out = vec![];
        s.process(b"ab\x1b[6n\x1b[c\x1b]11;?\x07\x1b[>0q\x1b[?u\x1b]52;c;?\x07\x1b[21t\x05c", &mut out);
        assert_eq!(out, b"abc");
        assert_eq!(
            String::from_utf8(s.take_replies()).unwrap(),
            "\x1b[1;3R\x1b[?6c\x1b]11;rgb:0000/0000/0000\x1b\\\x1bP>|ghostty 1.2\x1b\\\x1b[?0u"
        );
    }

    #[test]
    fn ordinary_output_is_forwarded_untouched() {
        let data = "\x1b[?2026h\x1b[1mhi\x1b[?2026l\x1b]52;c;aGk=\x07\x1b[>1u\x1b[?1049h\x1b]9;done\x07";
        let mut s = Screen::new(SIZE, true);
        let mut out = vec![];
        s.process(data.as_bytes(), &mut out);
        assert_eq!(String::from_utf8(out).unwrap(), data);
        assert!(s.take_attention());
    }

    #[test]
    fn many_keyboard_pushes_do_not_panic() {
        round_trip(&"\x1b[>1u".repeat(10_000));
    }

    #[test]
    fn fingerprint_ignores_what_does_not_stay() {
        let mut s = Screen::new(Size { cols: 20, rows: 3 }, true);
        let mut then = |data: &str| {
            s.process(data.as_bytes(), &mut vec![]);
            s.fingerprint()
        };
        let before = then("hello\r\n");
        assert_ne!(then("\x1b7checking"), before);
        assert_eq!(then("\r\x1b[K\x1b8"), before);
        assert_eq!(then("\x1b]2;title\x07\x1b[1;1H\x1b[31mhello\x1b[2;1H"), before);
        // The same screen again, but further on.
        let same = then("\x1b[H\x1b[Jx\r\nx\r\nx");
        assert_ne!(then("\r\nx"), same);
    }

    #[test]
    fn fingerprint_ignores_a_footer_that_changes_by_itself() {
        let mut s = Screen::new(Size { cols: 20, rows: 12 }, true);
        let mut then = |data: &str| {
            s.process(data.as_bytes(), &mut vec![]);
            s.fingerprint()
        };
        let before = then("\x1b[?1049h\x1b[Hreply\x1b[11;1H5h:90% 7d:55%\x1b[10;1H> ");
        assert_eq!(then("\x1b[11;1H\x1b[K7d:55%\x1b[10;3H"), before);
        // What is above or on the line itself counts.
        assert_ne!(then("\x1b[2;1Hanother\x1b[10;3H"), before);
        let asked = then("\x1b[10;1HAllow?");
        assert_ne!(asked, then("\x1b[10;1H>     "));
        // Without a line to type on, or with much below it, all of it counts.
        let hidden = then("\x1b[?25l");
        assert_ne!(then("\x1b[11;1Hdone\x1b[10;3H"), hidden);
        let top = then("\x1b[?25h\x1b[1;1H");
        assert_ne!(then("\x1b[11;1Hmore\x1b[1;1H"), top);
    }
}
