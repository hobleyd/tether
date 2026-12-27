//! The terminal itself: draws the screen and takes keyboard and mouse input.

use super::dialogs::{ns, rect, timer};
use crate::input::{self, Press};
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::*;
use objc2_core_foundation::{CFAttributedString, CFRetained, CGAffineTransform, CGRect, CGSize};
use objc2_core_graphics::CGContext;
use objc2_core_text::CTLine;
use objc2_foundation::{
    NSArray, NSAttributedString, NSAttributedStringKey, NSDictionary, NSNotFound, NSNumber, NSObjectProtocol,
    NSPoint, NSRange, NSRangePointer, NSRect, NSString, NSURL,
};
use std::cell::{Cell, RefCell};
use tether_core::alacritty_terminal::grid::{Dimensions, Scroll};
use tether_core::alacritty_terminal::term::TermMode;
use tether_core::client::Client;
use tether_core::keys::{self, Mods};
use tether_core::render::{self, At, BG, Button, FG, Rgb, Run};
use tether_core::screen::Size;

pub const FONT_SIZES: std::ops::RangeInclusive<f64> = 8.0..=36.0;
const CURSOR: Rgb = (0x4d, 0x74, 0xb0);
const PAD: f64 = 6.0;
/// The most rows to scroll at once in a program that scrolls itself. Each is a
/// message it must act on.
const PROGRAM_ROWS: f64 = 10.0;

struct Font {
    /// Regular, bold, italic, bold italic.
    faces: [Retained<NSFont>; 4],
    width: f64,
    height: f64,
    ascent: f64,
}

impl Font {
    fn new(size: f64) -> Font {
        let face = |name| {
            NSFont::fontWithName_size(&ns(name), size).unwrap_or_else(|| NSFont::systemFontOfSize(size))
        };
        let faces = ["Menlo-Regular", "Menlo-Bold", "Menlo-Italic", "Menlo-BoldItalic"].map(face);
        let sample = line("MMMMMMMMMM", &faces[0]);
        let null = std::ptr::null_mut;
        // SAFETY: null pointers are allowed for values that are not wanted.
        let width = unsafe { sample.typographic_bounds(null(), null(), null()) } / 10.0;
        let (up, down) = (faces[0].ascender(), -faces[0].descender());
        Font { faces, width, height: (up + down).ceil(), ascent: up.ceil() }
    }
}

/// Lay out text to be drawn in the context's fill colour.
fn line(text: &str, font: &NSFont) -> CFRetained<CTLine> {
    let yes = NSNumber::new_bool(true);
    let values: [&AnyObject; 2] = [font, &yes];
    // SAFETY: the attribute takes a boolean and the font attribute a font. NS
    // and CF attributed strings, and NSFont and CTFont, are interchangeable.
    unsafe {
        let from_context: &NSString =
            &*(objc2_core_text::kCTForegroundColorFromContextAttributeName as *const _ as *const NSString);
        let attributes = NSDictionary::from_slices(&[NSFontAttributeName, from_context], &values);
        let s = NSAttributedString::new_with_attributes(&ns(text), &attributes);
        CTLine::with_attributed_string(&*(Retained::as_ptr(&s) as *const CFAttributedString))
    }
}

/// What the mouse button that is down is doing.
#[derive(Clone, Copy, PartialEq)]
enum Dragging {
    No,
    /// Selecting, from this cell, word or line on.
    Select(At, At),
    /// The program gets the mouse. The cell it was last told about.
    Program(usize, usize),
}

pub struct Ivars {
    client: RefCell<Option<Client>>,
    font: RefCell<Font>,
    font_size: Cell<f64>,
    option_is_meta: Cell<bool>,
    size: Cell<Size>,
    /// Goes up with each change of size, so only the last one is sent.
    resizes: Cell<u32>,
    selection: Cell<Option<(At, At)>>,
    /// Lines in the scrollback when the selection was last put right.
    history: Cell<usize>,
    dragging: Cell<Dragging>,
    /// Points scrolled but not yet enough for a row.
    scrolled: Cell<f64>,
    /// Text of an input method that is not final yet.
    marked: RefCell<String>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "TetherTermView"]
    #[ivars = Ivars]
    pub struct TermView;

    unsafe impl NSObjectProtocol for TermView {}

    impl TermView {
        #[unsafe(method(drawRect:))]
        fn draw(&self, _: NSRect) {
            self.paint();
        }

        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(isOpaque))]
        fn is_opaque(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(becomeFirstResponder))]
        fn become_first_responder(&self) -> bool {
            self.setNeedsDisplay(true);
            true
        }

        #[unsafe(method(resignFirstResponder))]
        fn resign_first_responder(&self) -> bool {
            self.setNeedsDisplay(true);
            true
        }

        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, size: CGSize) {
            let _: () = unsafe { msg_send![super(self), setFrameSize: size] };
            self.fit();
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, e: &NSEvent) {
            if !self.key(e) {
                let _: () = unsafe { msg_send![super(self), keyDown: e] };
            }
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, e: &NSEvent) {
            self.press_mouse(e);
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, e: &NSEvent) {
            self.drag_mouse(e);
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, e: &NSEvent) {
            let was = self.ivars().dragging.replace(Dragging::No);
            if let Dragging::Program(..) = was {
                self.report(Button::Up, self.cell(e));
            }
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, e: &NSEvent) {
            let y = e.scrollingDeltaY();
            let height = self.ivars().font.borrow().height;
            let points = match y {
                0.0 => return,
                y if e.hasPreciseScrollingDeltas() => y,
                // A wheel counts in rows, and in fractions when turned slowly.
                y => y.signum() * y.abs().max(1.0) * height,
            };
            self.scroll(points, self.cell(e));
        }

        #[unsafe(method(copy:))]
        fn copy_selection(&self, _: Option<&AnyObject>) {
            let Some((a, b)) = self.ivars().selection.get() else { return };
            if let Some(t) = self.with_client(|c| render::selected_text(&c.view().screen, a, b)) {
                copy(&t);
            }
        }

        #[unsafe(method(paste:))]
        fn paste_text(&self, _: Option<&AnyObject>) {
            // SAFETY: a constant.
            let text = NSPasteboard::generalPasteboard().stringForType(unsafe { NSPasteboardTypeString });
            if let Some(t) = text {
                self.send(keys::paste(&t.to_string(), self.mode()));
            }
        }

        #[unsafe(method(selectAll:))]
        fn select_everything(&self, _: Option<&AnyObject>) {
            let all = self.with_client(|c| {
                let v = c.view();
                let g = v.screen.grid();
                ((-(g.history_size() as i32), 0), (g.screen_lines() as i32 - 1, g.columns() - 1))
            });
            self.select(all);
        }
    }

    unsafe impl NSMenuItemValidation for TermView {
        #[unsafe(method(validateMenuItem:))]
        fn validate(&self, item: &NSMenuItem) -> bool {
            let copying = item.action() == Some(objc2::sel!(copy:));
            self.with_client(|_| ()).is_some() && (!copying || self.ivars().selection.get().is_some())
        }
    }

    // How the system delivers typed text, with accents and input methods.
    unsafe impl NSTextInputClient for TermView {
        #[unsafe(method(insertText:replacementRange:))]
        fn insert_text(&self, text: &AnyObject, _: NSRange) {
            self.ivars().marked.borrow_mut().clear();
            self.send(keys::text(&plain(text), Mods::NONE));
            self.setNeedsDisplay(true);
        }

        #[unsafe(method(doCommandBySelector:))]
        fn do_command(&self, _: Sel) {
            // Keys with a meaning to terminals were handled before; the
            // default for the rest is to beep.
        }

        #[unsafe(method(setMarkedText:selectedRange:replacementRange:))]
        fn set_marked_text(&self, text: &AnyObject, _: NSRange, _: NSRange) {
            *self.ivars().marked.borrow_mut() = plain(text);
            self.setNeedsDisplay(true);
        }

        #[unsafe(method(unmarkText))]
        fn unmark_text(&self) {
            self.ivars().marked.borrow_mut().clear();
            self.setNeedsDisplay(true);
        }

        #[unsafe(method(selectedRange))]
        fn selected_range(&self) -> NSRange {
            NSRange::new(NSNotFound as usize, 0)
        }

        #[unsafe(method(markedRange))]
        fn marked_range(&self) -> NSRange {
            match self.ivars().marked.borrow().encode_utf16().count() {
                0 => NSRange::new(NSNotFound as usize, 0),
                n => NSRange::new(0, n),
            }
        }

        #[unsafe(method(hasMarkedText))]
        fn has_marked_text(&self) -> bool {
            !self.ivars().marked.borrow().is_empty()
        }

        #[unsafe(method_id(attributedSubstringForProposedRange:actualRange:))]
        fn substring(&self, _: NSRange, _: NSRangePointer) -> Option<Retained<NSAttributedString>> {
            None
        }

        #[unsafe(method_id(validAttributesForMarkedText))]
        fn valid_attributes(&self) -> Retained<NSArray<NSAttributedStringKey>> {
            NSArray::new()
        }

        /// Where an input method puts its list of candidates: at the cursor.
        #[unsafe(method(firstRectForCharacterRange:actualRange:))]
        fn first_rect(&self, _: NSRange, _: NSRangePointer) -> NSRect {
            let cursor = self.with_client(|c| render::frame(&c.view().screen, None).cursor).flatten();
            let (row, col, cells) = cursor.unwrap_or((0, 0, 1));
            let at = self.cell_rect(row, col, cells);
            let in_window = self.convertRect_toView(at, None);
            self.window().map_or(in_window, |w| w.convertRectToScreen(in_window))
        }

        #[unsafe(method(characterIndexForPoint:))]
        fn character_index(&self, _: NSPoint) -> usize {
            NSNotFound as usize
        }
    }
);

/// The text of a string that may have attributes.
fn plain(text: &AnyObject) -> String {
    match text.downcast_ref::<NSAttributedString>() {
        Some(s) => s.string().to_string(),
        None => text.downcast_ref::<NSString>().map(|s| s.to_string()).unwrap_or_default(),
    }
}

pub fn copy(text: &str) {
    let p = NSPasteboard::generalPasteboard();
    p.clearContents();
    // SAFETY: a constant.
    p.setString_forType(&ns(text), unsafe { NSPasteboardTypeString });
}

impl TermView {
    pub fn new(mtm: MainThreadMarker, font_size: f64, option_is_meta: bool) -> Retained<TermView> {
        let font_size = font_size.clamp(*FONT_SIZES.start(), *FONT_SIZES.end());
        let this = Self::alloc(mtm).set_ivars(Ivars {
            client: RefCell::default(),
            font: RefCell::new(Font::new(font_size)),
            font_size: Cell::new(font_size),
            option_is_meta: Cell::new(option_is_meta),
            size: Cell::new(Size { cols: 80, rows: 24 }),
            resizes: Cell::default(),
            selection: Cell::default(),
            history: Cell::default(),
            dragging: Cell::new(Dragging::No),
            scrolled: Cell::default(),
            marked: RefCell::default(),
        });
        // SAFETY: the superclass's designated initialiser.
        let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: rect(0.0, 0.0, 0.0, 0.0)] };
        // Otherwise a view may draw outside itself.
        this.setClipsToBounds(true);
        this
    }

    /// Show another session, or none. Leaves the last one running.
    pub fn set_client(&self, c: Option<Client>) {
        let iv = self.ivars();
        iv.selection.set(None);
        iv.dragging.set(Dragging::No);
        iv.scrolled.set(0.0);
        iv.marked.borrow_mut().clear();
        if let Some(input) = self.inputContext() {
            input.discardMarkedText();
        }
        // Dropped outside the borrow.
        let old = iv.client.replace(c);
        drop(old);
        self.setNeedsDisplay(true);
    }

    pub fn with_client<R>(&self, f: impl FnOnce(&Client) -> R) -> Option<R> {
        self.ivars().client.borrow().as_ref().map(f)
    }

    pub fn font_size(&self) -> f64 {
        self.ivars().font_size.get()
    }

    pub fn set_font_size(&self, size: f64) {
        let size = size.clamp(*FONT_SIZES.start(), *FONT_SIZES.end());
        self.ivars().font_size.set(size);
        *self.ivars().font.borrow_mut() = Font::new(size);
        self.fit();
        self.setNeedsDisplay(true);
    }

    pub fn option_is_meta(&self) -> bool {
        self.ivars().option_is_meta.get()
    }
    pub fn set_option_is_meta(&self, on: bool) {
        self.ivars().option_is_meta.set(on);
    }

    /// Rows and columns that fit now.
    fn fitting(&self) -> Size {
        let f = self.ivars().font.borrow();
        let b = self.bounds().size;
        let fit = |space: f64, each: f64| (space / each).floor().max(0.0) as u16;
        Size { cols: fit(b.width - 2.0 * PAD, f.width), rows: fit(b.height - PAD, f.height) }.clamped()
    }

    /// Take the size that fits now, for a session about to be shown.
    pub fn settle(&self) -> Size {
        let size = self.fitting();
        self.ivars().size.set(size);
        size
    }

    /// Follow a change of size. Programs redraw on each one, so while the
    /// window is being dragged tell them only when it pauses.
    fn fit(&self) {
        let iv = self.ivars();
        let n = iv.resizes.get().wrapping_add(1);
        iv.resizes.set(n);
        let me = Weak::from(self);
        timer(0.08, false, move |_| {
            let Some(me) = me.load() else { return };
            if me.ivars().resizes.get() == n && me.fitting() != me.ivars().size.get() {
                let size = me.settle();
                me.ivars().selection.set(None);
                me.with_client(|c| c.resize(size));
                me.setNeedsDisplay(true);
            }
        });
    }

    /// Something changed on the screen.
    pub fn refresh(&self) {
        let iv = self.ivars();
        // The selection counts lines from the top of the screen, and these
        // move up as output arrives.
        let now = self.with_client(|c| c.view().screen.grid().history_size()).unwrap_or(0);
        let moved = now.saturating_sub(iv.history.replace(now)) as i32;
        let shift = |(l, c): At| (l - moved, c);
        if moved > 0 {
            iv.selection.set(iv.selection.get().map(|(a, b)| (shift(a), shift(b))));
            if let Dragging::Select(a, b) = iv.dragging.get() {
                iv.dragging.set(Dragging::Select(shift(a), shift(b)));
            }
        }
        self.setNeedsDisplay(true);
    }

    fn select(&self, s: Option<(At, At)>) {
        self.ivars().selection.set(s);
        let lines = self.with_client(|c| c.view().screen.grid().history_size()).unwrap_or(0);
        self.ivars().history.set(lines);
        self.setNeedsDisplay(true);
    }

    /// The row and column under the mouse, or the nearest one.
    fn cell(&self, e: &NSEvent) -> (usize, usize) {
        let p = self.convertPoint_fromView(e.locationInWindow(), None);
        let f = self.ivars().font.borrow();
        let size = self.ivars().size.get();
        let at = |v: f64, n: u16| (v.max(0.0) as usize).min(n.saturating_sub(1) as usize);
        (at(p.y / f.height, size.rows), at((p.x - PAD) / f.width, size.cols))
    }

    fn cell_rect(&self, row: usize, col: usize, cells: usize) -> CGRect {
        let font = self.ivars().font.borrow();
        let scale = self.window().map_or(2.0, |w| w.backingScaleFactor()).max(1.0);
        // Whole pixels, so that neighbouring backgrounds meet without a seam.
        let snap = |v: f64| (v * scale).round() / scale;
        let x = snap(PAD + col as f64 * font.width);
        let right = snap(PAD + (col + cells) as f64 * font.width);
        rect(x, row as f64 * font.height, right - x, font.height)
    }

    fn focused(&self) -> bool {
        let Some(w) = self.window() else { return false };
        let me: *const TermView = self;
        w.isKeyWindow() && w.firstResponder().is_some_and(|r| Retained::as_ptr(&r).cast() == me)
    }

    fn paint(&self) {
        let Some(ctx) = NSGraphicsContext::currentContext().map(|c| c.CGContext()) else { return };
        let c = Some(&*ctx);
        let iv = self.ivars();
        let fill = |(r, g, b): Rgb| {
            let f = |v: u8| v as f64 / 255.0;
            CGContext::set_rgb_fill_color(c, f(r), f(g), f(b), 1.0);
        };
        fill(BG);
        CGContext::fill_rect(c, self.bounds());
        let Some(frame) = self.with_client(|c| render::frame(&c.view().screen, iv.selection.get())) else {
            return;
        };
        for r in &frame.runs {
            if let Some(bg) = r.bg {
                fill(bg);
                CGContext::fill_rect(c, self.cell_rect(r.row, r.col, r.cells));
            }
        }
        if let Some((row, col, cells)) = frame.cursor {
            let at = self.cell_rect(row, col, cells);
            if self.focused() {
                fill(CURSOR);
                CGContext::fill_rect(c, at);
            } else {
                let f = |v: u8| v as f64 / 255.0;
                CGContext::set_rgb_stroke_color(c, f(CURSOR.0), f(CURSOR.1), f(CURSOR.2), 1.0);
                let inner =
                    rect(at.origin.x + 0.5, at.origin.y + 0.5, at.size.width - 1.0, at.size.height - 1.0);
                CGContext::stroke_rect(c, inner);
            }
        }
        // This view's y axis points down and CoreText's up.
        CGContext::set_text_matrix(
            c,
            CGAffineTransform { a: 1.0, b: 0.0, c: 0.0, d: -1.0, tx: 0.0, ty: 0.0 },
        );
        let font = iv.font.borrow();
        for r in &frame.runs {
            fill(r.fg);
            self.paint_text(&ctx, r, &font);
        }
        let marked = iv.marked.borrow();
        if let Some((row, col, _)) = frame.cursor.filter(|_| !marked.is_empty()) {
            let text = line(&marked, &font.faces[0]);
            let null = std::ptr::null_mut;
            // SAFETY: null pointers are allowed for values that are not wanted.
            let width = unsafe { text.typographic_bounds(null(), null(), null()) };
            let at = self.cell_rect(row, col, 1);
            fill(BG);
            CGContext::fill_rect(c, rect(at.origin.x, at.origin.y, width, at.size.height));
            fill(FG);
            CGContext::set_text_position(c, at.origin.x, at.origin.y + font.ascent);
            // SAFETY: a valid line and context.
            unsafe { text.draw(&ctx) };
            CGContext::fill_rect(c, rect(at.origin.x, at.origin.y + font.ascent + 1.0, width, 1.0));
        }
    }

    fn paint_text(&self, ctx: &CGContext, r: &Run, font: &Font) {
        let c = Some(ctx);
        let at = self.cell_rect(r.row, r.col, r.cells);
        let base = at.origin.y + font.ascent;
        if !r.text.trim().is_empty() {
            let face = &font.faces[r.bold as usize + 2 * r.italic as usize];
            CGContext::set_text_position(c, PAD + r.col as f64 * font.width, base);
            // SAFETY: a valid line and context.
            unsafe { line(&r.text, face).draw(ctx) };
        }
        let rule = |y: f64| CGContext::fill_rect(c, rect(at.origin.x, y, at.size.width, 1.0));
        if r.underline {
            rule(base + 1.0);
        }
        if r.strike {
            rule(at.origin.y + font.height / 2.0);
        }
    }

    /// Send input, going back to the end of the scrollback as terminals do.
    fn send(&self, data: Vec<u8>) {
        if data.is_empty() {
            return;
        }
        self.ivars().selection.set(None);
        self.with_client(|c| {
            c.view().screen.scroll(Scroll::Bottom);
            c.input(data);
        });
        self.setNeedsDisplay(true);
    }

    fn mode(&self) -> TermMode {
        self.with_client(|c| c.view().screen.mode()).unwrap_or(TermMode::empty())
    }

    /// The window came to the front or left it. Some programs want to know.
    pub fn focus_changed(&self, on: bool) {
        if self.mode().contains(TermMode::FOCUS_IN_OUT) {
            self.with_client(|c| c.input(if on { b"\x1b[I".to_vec() } else { b"\x1b[O".to_vec() }));
        }
        self.setNeedsDisplay(true);
    }

    /// Returns false for a key that is not for the terminal.
    fn key(&self, e: &NSEvent) -> bool {
        // An input method in the middle of a word gets every key.
        if !self.ivars().marked.borrow().is_empty() {
            self.interpretKeyEvents(&NSArray::from_slice(&[e]));
            return true;
        }
        let flags = e.modifierFlags();
        let mods = Mods {
            shift: flags.contains(NSEventModifierFlags::Shift),
            alt: flags.contains(NSEventModifierFlags::Option),
            ctrl: flags.contains(NSEventModifierFlags::Control),
        };
        if mods == Mods::SHIFT && render::own_scrollback(self.mode()) {
            let to = match e.keyCode() {
                116 => Some(Scroll::PageUp),
                121 => Some(Scroll::PageDown),
                115 => Some(Scroll::Top),
                119 => Some(Scroll::Bottom),
                _ => None,
            };
            if let Some(to) = to {
                self.with_client(|c| c.view().screen.scroll(to));
                self.setNeedsDisplay(true);
                return true;
            }
        }
        let command = flags.contains(NSEventModifierFlags::Command);
        let text = |s: Option<Retained<NSString>>| s.map(|s| s.to_string()).unwrap_or_default();
        let (characters, plain) = (text(e.characters()), text(e.charactersIgnoringModifiers()));
        let press = Press { code: e.keyCode(), mods, command, characters: &characters, plain: &plain };
        match input::press(&press, self.option_is_meta(), self.mode()) {
            Some(data) => self.send(data),
            None if command => return false,
            None => self.interpretKeyEvents(&NSArray::from_slice(&[e])),
        }
        true
    }

    /// Tell the program about the mouse.
    fn report(&self, b: Button, at: (usize, usize)) {
        self.with_client(|c| {
            let data = render::left_button(c.view().screen.mode(), b, at);
            c.input(data);
        });
    }

    /// The cell under the mouse as the selection counts it.
    fn at(&self, (row, col): (usize, usize)) -> Option<At> {
        self.with_client(|c| (row as i32 - c.view().screen.grid().display_offset() as i32, col))
    }

    fn press_mouse(&self, e: &NSEvent) {
        if let Some(w) = self.window() {
            w.makeFirstResponder(Some(self));
        }
        let cell = self.cell(e);
        let Some(at) = self.at(cell) else { return };
        let flags = e.modifierFlags();
        if flags.contains(NSEventModifierFlags::Command) {
            let url = self.with_client(|c| render::link(&c.view().screen, at)).flatten();
            if let Some(url) = url.and_then(|u| NSURL::URLWithString(&ns(&u))) {
                NSWorkspace::sharedWorkspace().openURL(&url);
            }
            return;
        }
        // Shift, or Option as in Terminal, selects text in programs that use the mouse.
        let ours = flags.intersects(NSEventModifierFlags::Shift | NSEventModifierFlags::Option);
        if render::wants_mouse(self.mode()) && !ours {
            self.select(None);
            self.ivars().dragging.set(Dragging::Program(cell.0, cell.1));
            return self.report(Button::Down, cell);
        }
        let picked = match e.clickCount() {
            0 | 1 => None,
            2 => self.with_client(|c| render::word(&c.view().screen, at)),
            _ => self.with_client(|c| render::whole_line(&c.view().screen, at.0)),
        };
        self.select(picked);
        let (a, b) = picked.unwrap_or((at, at));
        self.ivars().dragging.set(Dragging::Select(a, b));
    }

    fn drag_mouse(&self, e: &NSEvent) {
        let cell = self.cell(e);
        match self.ivars().dragging.get() {
            Dragging::No => {}
            Dragging::Program(row, col) if (row, col) == cell => {}
            Dragging::Program(..) => {
                self.ivars().dragging.set(Dragging::Program(cell.0, cell.1));
                self.report(Button::Drag, cell);
            }
            Dragging::Select(a, b) => {
                // Past the edge, scroll along.
                let y = self.convertPoint_fromView(e.locationInWindow(), None).y;
                let past = if y < 0.0 { 1 } else { -((y > self.bounds().size.height) as i32) };
                if past != 0 && render::own_scrollback(self.mode()) {
                    self.with_client(|c| c.view().screen.scroll(Scroll::Delta(past)));
                }
                if let Some(at) = self.at(cell) {
                    self.select(Some((a.min(at), b.max(at))));
                }
            }
        }
    }

    fn scroll(&self, points: f64, at: (usize, usize)) {
        let iv = self.ivars();
        let height = iv.font.borrow().height;
        let total = iv.scrolled.get() + points;
        let steps = (total / height).trunc();
        iv.scrolled.set(total - steps * height);
        if steps == 0.0 {
            return;
        }
        self.with_client(|c| {
            let mut v = c.view();
            let own = render::own_scrollback(v.screen.mode());
            let steps = if own { steps } else { steps.clamp(-PROGRAM_ROWS, PROGRAM_ROWS) };
            let data = render::scroll(&mut v.screen, steps as i32, at);
            drop(v);
            // Not `send`, which would jump back to the end.
            c.input(data);
        });
        self.setNeedsDisplay(true);
    }
}

/// The menu for a click with the right button.
pub fn context_menu(mtm: MainThreadMarker) -> Retained<NSMenu> {
    let menu = NSMenu::new(mtm);
    for (title, action) in [
        ("Copy", objc2::sel!(copy:)),
        ("Paste", objc2::sel!(paste:)),
        ("Select All", objc2::sel!(selectAll:)),
    ] {
        // SAFETY: the view answers to these.
        unsafe { menu.addItemWithTitle_action_keyEquivalent(&ns(title), Some(action), &ns("")) };
    }
    menu
}
