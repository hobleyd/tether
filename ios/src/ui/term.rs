//! The terminal itself: draws the screen and takes keyboard and touch input.

use super::widgets::*;
use crate::client::Client;
use crate::keys::{self, Action, Key, Latch, Mods};
use crate::render::{self, At, BG, Rgb, Run};
use objc2::rc::{Retained, Weak};
use objc2::runtime::AnyObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_core_foundation::{CFAttributedString, CGAffineTransform, CGPoint, CGRect, CGSize};
use objc2_core_graphics::CGContext;
use objc2_core_text::CTLine;
use objc2_foundation::{
    NSAttributedString, NSDictionary, NSNumber, NSObjectProtocol, NSSet, NSString, NSTimer,
};
use objc2_ui_kit::*;
use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};
use tether_core::alacritty_terminal::grid::Scroll;
use tether_core::alacritty_terminal::term::TermMode;
use tether_core::screen::Size;

pub const FONT_SIZES: std::ops::RangeInclusive<f64> = 7.0..=24.0;
const CURSOR: Rgb = (0x4d, 0x74, 0xb0);
const PAD: f64 = 3.0;
/// The longest between the taps of a double tap.
const DOUBLE_TAP: Duration = Duration::from_millis(500);
/// The most rows a second to glide in a program that scrolls itself.
const PROGRAM_ROWS: f64 = 120.0;

struct Font {
    /// Regular, bold, italic, bold italic.
    faces: [Retained<UIFont>; 4],
    width: f64,
    height: f64,
    ascent: f64,
}

impl Font {
    fn new(size: f64) -> Font {
        let face = |name| {
            UIFont::fontWithName_size(&ns(name), size).unwrap_or_else(|| UIFont::systemFontOfSize(size))
        };
        let faces = ["Menlo-Regular", "Menlo-Bold", "Menlo-Italic", "Menlo-BoldItalic"].map(face);
        let sample = line("MMMMMMMMMM", &faces[0]);
        let null = std::ptr::null_mut;
        // SAFETY: null pointers are allowed for values that are not wanted.
        let width = unsafe { sample.typographic_bounds(null(), null(), null()) } / 10.0;
        // SAFETY: plain getters.
        let (up, down) = unsafe { (faces[0].ascender(), -faces[0].descender()) };
        Font { faces, width, height: (up + down).ceil(), ascent: up.ceil() }
    }
}

/// Lay out text to be drawn in the context's fill colour.
fn line(text: &str, font: &UIFont) -> objc2_core_foundation::CFRetained<CTLine> {
    let yes = NSNumber::new_bool(true);
    let values: [&AnyObject; 2] = [font, &yes];
    // SAFETY: the attribute takes a boolean and the font attribute a font. NS
    // and CF attributed strings, and UIFont and CTFont, are interchangeable.
    unsafe {
        let from_context: &NSString =
            &*(objc2_core_text::kCTForegroundColorFromContextAttributeName as *const _ as *const NSString);
        let attributes = NSDictionary::from_slices(&[NSFontAttributeName, from_context], &values);
        let s = NSAttributedString::new_with_attributes(&ns(text), &attributes);
        CTLine::with_attributed_string(&*(Retained::as_ptr(&s) as *const CFAttributedString))
    }
}

/// Shows a short message.
type Toast = Box<dyn Fn(&str)>;

pub struct Ivars {
    client: RefCell<Option<Client>>,
    font: RefCell<Font>,
    font_size: Cell<f64>,
    size: Cell<Size>,
    ctrl: Cell<Latch>,
    alt: Cell<Latch>,
    tapped_latch: Cell<Option<Instant>>,
    /// Shows the state of ctrl and alt.
    latch_buttons: RefCell<Vec<(Action, Retained<UIButton>)>>,
    selection: Cell<Option<(At, At)>>,
    /// Where a selection started, as the word under the finger.
    anchor: Cell<Option<(At, At)>>,
    /// Points scrolled but not yet enough for a row.
    scrolled: Cell<f64>,
    fling: RefCell<Option<Retained<NSTimer>>>,
    /// Points a second, while gliding.
    speed: Cell<f64>,
    /// What was left of it when the finger came down again.
    glide: Cell<f64>,
    pinch_from: Cell<f64>,
    toast: RefCell<Option<Toast>>,
    /// Whether the session was running Claude Code when it was opened.
    claude: bool,
    last_tap: Cell<Option<Tap>>,
}

/// A tap that was sent to the program and is still the last thing done.
#[derive(Clone, Copy)]
struct Tap {
    when: Instant,
    at: At,
    double: bool,
}

define_class!(
    #[unsafe(super(UIView))]
    #[thread_kind = MainThreadOnly]
    #[name = "TetherTermView"]
    #[ivars = Ivars]
    pub struct TermView;

    unsafe impl NSObjectProtocol for TermView {}

    impl TermView {
        #[unsafe(method(drawRect:))]
        fn draw(&self, _: CGRect) {
            self.paint();
        }

        #[unsafe(method(canBecomeFirstResponder))]
        fn can_become_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(becomeFirstResponder))]
        fn become_first_responder(&self) -> bool {
            let r: bool = unsafe { msg_send![super(self), becomeFirstResponder] };
            self.setNeedsDisplay();
            r
        }

        #[unsafe(method(resignFirstResponder))]
        fn resign_first_responder(&self) -> bool {
            let r: bool = unsafe { msg_send![super(self), resignFirstResponder] };
            self.setNeedsDisplay();
            r
        }

        #[unsafe(method(pressesBegan:withEvent:))]
        fn presses_began(&self, presses: &NSSet<UIPress>, event: Option<&UIPressesEvent>) {
            let mut handled = false;
            for p in presses.iter() {
                handled |= p.key(self.mtm()).is_some_and(|k| self.hardware_key(&k));
            }
            if !handled {
                let _: () = unsafe { msg_send![super(self), pressesBegan: presses, withEvent: event] };
            }
        }

        #[unsafe(method(tapped:))]
        fn tapped(&self, g: &UITapGestureRecognizer) {
            // A tap while gliding only stops it.
            if self.stop_fling() {
                return;
            }
            if self.ivars().selection.take().is_some() {
                self.setNeedsDisplay();
            } else if !self.isFirstResponder() {
                self.becomeFirstResponder();
            } else {
                let at = self.cell(g.locationInView(Some(self)));
                let before = self.ivars().last_tap.get();
                let clicked = self.with_client(|c| {
                    let v = c.view();
                    let line = at.0 as i32 - v.screen.grid().display_offset() as i32;
                    let word = render::word(&v.screen, (line, at.1));
                    let double = before.is_some_and(|t| {
                        !t.double && t.when.elapsed() < DOUBLE_TAP && (word.0..=word.1).contains(&t.at)
                    });
                    let tap = Tap { when: Instant::now(), at: (line, at.1), double };
                    (render::click(&v.screen, at), tap)
                });
                let Some((click, tap)) = clicked.filter(|(click, _)| !click.is_empty()) else { return };
                self.send(click);
                self.ivars().last_tap.set(Some(tap));
            }
        }

        #[unsafe(method(panned:))]
        fn panned(&self, g: &UIPanGestureRecognizer) {
            let y = g.translationInView(Some(self)).y;
            g.setTranslation_inView(CGPoint::new(0.0, 0.0), Some(self));
            let at = self.cell(g.locationInView(Some(self)));
            match g.state() {
                UIGestureRecognizerState::Began => {
                    let left = if self.stop_fling() { self.ivars().speed.get() } else { 0.0 };
                    self.ivars().glide.set(left);
                    self.ivars().scrolled.set(0.0);
                    self.scroll(y, at);
                }
                UIGestureRecognizerState::Changed => self.scroll(y, at),
                UIGestureRecognizerState::Ended => self.start_fling(g.velocityInView(Some(self)).y, at),
                _ => {}
            }
        }

        #[unsafe(method(pinched:))]
        fn pinched(&self, g: &UIPinchGestureRecognizer) {
            match g.state() {
                UIGestureRecognizerState::Began => self.ivars().pinch_from.set(self.font_size()),
                UIGestureRecognizerState::Changed => {
                    self.set_font_size((self.ivars().pinch_from.get() * g.scale()).round());
                }
                _ => {}
            }
        }

        #[unsafe(method(held:))]
        fn held(&self, g: &UILongPressGestureRecognizer) {
            let (row, col) = self.cell(g.locationInView(Some(self)));
            let iv = self.ivars();
            let touched = self.with_client(|c| {
                let v = c.view();
                let at = (row as i32 - v.screen.grid().display_offset() as i32, col);
                (at, render::word(&v.screen, at))
            });
            let Some((at, word)) = touched else { return };
            match g.state() {
                UIGestureRecognizerState::Began => {
                    self.stop_fling();
                    iv.last_tap.set(None);
                    UIImpactFeedbackGenerator::new(self.mtm()).impactOccurred();
                    iv.anchor.set(Some(word));
                    iv.selection.set(Some(word));
                }
                UIGestureRecognizerState::Changed => {
                    if let Some((from, to)) = iv.anchor.get() {
                        iv.selection.set(Some((from.min(at), to.max(at))));
                    }
                }
                UIGestureRecognizerState::Ended => {
                    let Some((a, b)) = iv.selection.get() else { return };
                    let text = self.with_client(|c| render::selected_text(&c.view().screen, a, b));
                    if let Some(text) = text.filter(|t| !t.trim().is_empty()) {
                        copy(&text);
                        self.say("Copied");
                    }
                }
                _ => iv.selection.set(None),
            }
            self.setNeedsDisplay();
        }
    }

    // Only this, not the full UITextInput: iOS then has no text to correct,
    // and leaves out its double-space full stop.
    unsafe impl UIKeyInput for TermView {
        #[unsafe(method(hasText))]
        fn has_text(&self) -> bool {
            true
        }

        #[unsafe(method(insertText:))]
        fn insert_text(&self, text: &NSString) {
            self.type_text(&text.to_string());
        }

        #[unsafe(method(deleteBackward))]
        fn delete_backward(&self) {
            self.press(Key::Backspace, Mods::NONE);
        }
    }

    // Type exactly what is tapped.
    unsafe impl UITextInputTraits for TermView {
        #[unsafe(method(autocapitalizationType))]
        fn autocapitalization(&self) -> UITextAutocapitalizationType {
            UITextAutocapitalizationType::None
        }
        #[unsafe(method(autocorrectionType))]
        fn autocorrection(&self) -> UITextAutocorrectionType {
            UITextAutocorrectionType::No
        }
        #[unsafe(method(spellCheckingType))]
        fn spell_checking(&self) -> UITextSpellCheckingType {
            UITextSpellCheckingType::No
        }
        #[unsafe(method(smartQuotesType))]
        fn smart_quotes(&self) -> UITextSmartQuotesType {
            UITextSmartQuotesType::No
        }
        #[unsafe(method(smartDashesType))]
        fn smart_dashes(&self) -> UITextSmartDashesType {
            UITextSmartDashesType::No
        }
        #[unsafe(method(smartInsertDeleteType))]
        fn smart_insert_delete(&self) -> UITextSmartInsertDeleteType {
            UITextSmartInsertDeleteType::No
        }
        #[unsafe(method(inlinePredictionType))]
        fn inline_prediction(&self) -> UITextInlinePredictionType {
            UITextInlinePredictionType::No
        }
        #[unsafe(method(keyboardType))]
        fn keyboard_type(&self) -> UIKeyboardType {
            UIKeyboardType::Default
        }
        #[unsafe(method(keyboardAppearance))]
        fn keyboard_appearance(&self) -> UIKeyboardAppearance {
            UIKeyboardAppearance::Dark
        }
        #[unsafe(method(returnKeyType))]
        fn return_key(&self) -> UIReturnKeyType {
            UIReturnKeyType::Default
        }
    }
);

pub fn copy(text: &str) {
    // SAFETY: a plain string.
    unsafe { UIPasteboard::generalPasteboard().setString(Some(&ns(text))) };
}

impl TermView {
    pub fn new(mtm: MainThreadMarker, font_size: f64, claude: bool) -> Retained<TermView> {
        let this = Self::alloc(mtm).set_ivars(Ivars {
            client: RefCell::default(),
            font: RefCell::new(Font::new(font_size)),
            font_size: Cell::new(font_size),
            size: Cell::new(Size { cols: 0, rows: 0 }),
            ctrl: Cell::default(),
            alt: Cell::default(),
            tapped_latch: Cell::default(),
            latch_buttons: RefCell::default(),
            selection: Cell::default(),
            anchor: Cell::default(),
            scrolled: Cell::default(),
            fling: RefCell::default(),
            speed: Cell::default(),
            glide: Cell::default(),
            pinch_from: Cell::default(),
            toast: RefCell::default(),
            claude,
            last_tap: Cell::default(),
        });
        // SAFETY: the superclass's designated initialiser.
        let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: CGRect::ZERO] };
        this.setBackgroundColor(Some(&color(BG)));
        this.setContentMode(UIViewContentMode::Redraw);
        this.setClipsToBounds(true);
        // SAFETY: each selector is defined above and takes its recogniser. The
        // recognisers do not outlive the view, which owns them.
        unsafe {
            let tap = UITapGestureRecognizer::alloc(mtm);
            this.addGestureRecognizer(&UITapGestureRecognizer::initWithTarget_action(
                tap,
                Some(&this),
                Some(sel!(tapped:)),
            ));
            let pan = UIPanGestureRecognizer::alloc(mtm);
            let pan = UIPanGestureRecognizer::initWithTarget_action(pan, Some(&this), Some(sel!(panned:)));
            pan.setMaximumNumberOfTouches(1);
            this.addGestureRecognizer(&pan);
            let pinch = UIPinchGestureRecognizer::alloc(mtm);
            this.addGestureRecognizer(&UIPinchGestureRecognizer::initWithTarget_action(
                pinch,
                Some(&this),
                Some(sel!(pinched:)),
            ));
            let hold = UILongPressGestureRecognizer::alloc(mtm);
            this.addGestureRecognizer(&UILongPressGestureRecognizer::initWithTarget_action(
                hold,
                Some(&this),
                Some(sel!(held:)),
            ));
        }
        this
    }

    pub fn set_client(&self, c: Option<Client>) {
        // Dropped outside the borrow.
        let old = self.ivars().client.replace(c);
        drop(old);
    }

    pub fn with_client<R>(&self, f: impl FnOnce(&Client) -> R) -> Option<R> {
        self.ivars().client.borrow().as_ref().map(f)
    }

    pub fn on_toast(&self, f: impl Fn(&str) + 'static) {
        *self.ivars().toast.borrow_mut() = Some(Box::new(f));
    }

    fn say(&self, text: &str) {
        if let Some(f) = &*self.ivars().toast.borrow() {
            f(text);
        }
    }

    pub fn font_size(&self) -> f64 {
        self.ivars().font_size.get()
    }

    pub fn set_font_size(&self, size: f64) {
        let size = size.clamp(*FONT_SIZES.start(), *FONT_SIZES.end());
        if size != self.font_size() {
            self.ivars().font_size.set(size);
            *self.ivars().font.borrow_mut() = Font::new(size);
            self.setNeedsDisplay();
            // The controller works out the new number of rows and columns.
            if let Some(v) = self.superview() {
                v.setNeedsLayout();
            }
        }
    }

    /// Rows and columns that fit now.
    pub fn fitting(&self) -> Size {
        let f = self.ivars().font.borrow();
        let b = self.bounds().size;
        let fit = |space: f64, each: f64| (space / each).floor().max(0.0) as u16;
        Size { cols: fit(b.width - 2.0 * PAD, f.width), rows: fit(b.height, f.height) }
    }

    /// What is drawn now, which follows `fitting` after a moment.
    pub fn set_size(&self, size: Size) {
        self.ivars().size.set(size);
    }
    pub fn size(&self) -> Size {
        self.ivars().size.get()
    }

    /// While the keyboard slides in, keep the bottom rows in view.
    fn top(&self) -> f64 {
        let rows = self.size().rows as f64 * self.ivars().font.borrow().height;
        (self.bounds().size.height - rows).min(0.0)
    }

    /// The row and column under a touch.
    fn cell(&self, p: CGPoint) -> (usize, usize) {
        let f = self.ivars().font.borrow();
        let size = self.size();
        let at = |v: f64, n: u16| (v.max(0.0) as usize).min(n.saturating_sub(1) as usize);
        (at((p.y - self.top()) / f.height, size.rows), at((p.x - PAD) / f.width, size.cols))
    }

    fn paint(&self) {
        let Some(ctx) = UIGraphicsGetCurrentContext() else { return };
        let c = Some(&*ctx);
        let iv = self.ivars();
        let Some(frame) = self.with_client(|c| render::frame(&c.view().screen, iv.selection.get())) else {
            return;
        };
        let font = iv.font.borrow();
        let top = self.top();
        let scale = self.contentScaleFactor().max(1.0);
        // Whole pixels, so that neighbouring backgrounds meet without a seam.
        let snap = |v: f64| (v * scale).round() / scale;
        let rect = |row: usize, col: usize, cells: usize| {
            let x = snap(PAD + col as f64 * font.width);
            let right = snap(PAD + (col + cells) as f64 * font.width);
            CGRect::new(CGPoint::new(x, top + row as f64 * font.height), CGSize::new(right - x, font.height))
        };
        let fill = |(r, g, b): Rgb| {
            let f = |v: u8| v as f64 / 255.0;
            CGContext::set_rgb_fill_color(c, f(r), f(g), f(b), 1.0);
        };
        for r in &frame.runs {
            if let Some(bg) = r.bg {
                fill(bg);
                CGContext::fill_rect(c, rect(r.row, r.col, r.cells));
            }
        }
        if let Some((row, col, cells)) = frame.cursor {
            let at = rect(row, col, cells);
            if self.isFirstResponder() {
                fill(CURSOR);
                CGContext::fill_rect(c, at);
            } else {
                let f = |v: u8| v as f64 / 255.0;
                CGContext::set_rgb_stroke_color(c, f(CURSOR.0), f(CURSOR.1), f(CURSOR.2), 1.0);
                let inner = CGSize::new(at.size.width - 1.0, at.size.height - 1.0);
                CGContext::stroke_rect(
                    c,
                    CGRect::new(CGPoint::new(at.origin.x + 0.5, at.origin.y + 0.5), inner),
                );
            }
        }
        // UIKit's y axis points down and CoreText's up.
        CGContext::set_text_matrix(
            c,
            CGAffineTransform { a: 1.0, b: 0.0, c: 0.0, d: -1.0, tx: 0.0, ty: 0.0 },
        );
        for r in &frame.runs {
            fill(r.fg);
            self.paint_text(&ctx, r, &font, rect(r.row, r.col, r.cells));
        }
    }

    fn paint_text(&self, ctx: &CGContext, r: &Run, font: &Font, at: CGRect) {
        let c = Some(ctx);
        let base = at.origin.y + font.ascent;
        if !r.text.trim().is_empty() {
            let face = &font.faces[r.bold as usize + 2 * r.italic as usize];
            CGContext::set_text_position(c, PAD + r.col as f64 * font.width, base);
            // SAFETY: a valid line and context.
            unsafe { line(&r.text, face).draw(ctx) };
        }
        let rule = |y: f64| {
            CGContext::fill_rect(
                c,
                CGRect::new(CGPoint::new(at.origin.x, y), CGSize::new(at.size.width, 1.0)),
            )
        };
        if r.underline {
            rule(base + 1.0);
        }
        if r.strike {
            rule(at.origin.y + font.height / 2.0);
        }
    }

    /// Send input, going back to the end of the scrollback as terminals do.
    pub fn send(&self, data: Vec<u8>) {
        if data.is_empty() {
            return;
        }
        self.stop_fling();
        self.ivars().selection.set(None);
        self.ivars().last_tap.set(None);
        self.with_client(|c| {
            c.view().screen.scroll(Scroll::Bottom);
            c.input(data);
        });
        self.setNeedsDisplay();
    }

    /// Text from the keyboard or the row above it.
    fn type_text(&self, text: &str) {
        let m = self.take_latches();
        let mut data = keys::text(text, m);
        // Return submits the prompt, so it must not change it.
        let types = m == Mods::NONE && !text.is_empty() && !text.contains(char::is_control);
        if types && self.replaces_word() {
            data.splice(0..0, keys::key(Key::Backspace, Mods::NONE, self.mode()));
        }
        self.send(data);
    }

    /// Whether new text should first delete the word that was just double-tapped.
    /// Claude Code selects a word in its prompt, and backspace deletes it, but
    /// typing or pasting inserts in the middle of the word. It drops the
    /// selection when the terminal changes size, as when the compose box opens.
    fn replaces_word(&self) -> bool {
        let iv = self.ivars();
        let Some(tap) = iv.last_tap.get().filter(|t| t.double) else { return false };
        self.with_client(|c| {
            let v = c.view();
            (iv.claude || keys::is_claude("", v.screen.title()))
                && render::selected_by_program(&v.screen, tap.at)
        })
        .unwrap_or(false)
    }

    fn mode(&self) -> TermMode {
        self.with_client(|c| c.view().screen.mode()).unwrap_or(TermMode::empty())
    }

    pub fn press(&self, k: Key, m: Mods) {
        let m = m.or(self.take_latches());
        self.send(keys::key(k, m, self.mode()));
    }

    /// Text to insert as one piece.
    pub fn paste(&self, text: &str) {
        let mut data = keys::paste(text, self.mode());
        // Control characters are dropped, which may leave nothing to insert.
        if text.contains(|c: char| !c.is_control()) && self.replaces_word() {
            data.splice(0..0, keys::key(Key::Backspace, Mods::NONE, self.mode()));
        }
        self.send(data);
    }

    pub fn perform(&self, a: Action) {
        let iv = self.ivars();
        match a {
            Action::Press(k, m) => self.press(k, m),
            Action::Text(t) => self.type_text(t),
            Action::Ctrl(c) => {
                let m = self.take_latches().or(Mods { ctrl: true, ..Mods::NONE });
                self.send(keys::text(&c.to_string(), m));
            }
            Action::LatchCtrl | Action::LatchAlt => {
                let quickly = iv.tapped_latch.replace(Some(Instant::now()));
                let quickly = quickly.is_some_and(|t| t.elapsed().as_millis() < 400);
                let latch = if a == Action::LatchCtrl { &iv.ctrl } else { &iv.alt };
                latch.set(latch.get().tap(quickly));
                self.show_latches();
            }
            Action::Paste => {
                // SAFETY: a plain getter.
                match unsafe { UIPasteboard::generalPasteboard().string() } {
                    Some(s) => self.paste(&s.to_string()),
                    None => self.say("Nothing to paste"),
                }
            }
        }
    }

    pub fn track_latch(&self, a: Action, b: Retained<UIButton>) {
        self.ivars().latch_buttons.borrow_mut().push((a, b));
    }

    fn take_latches(&self) -> Mods {
        let iv = self.ivars();
        let m = Mods { shift: false, ctrl: iv.ctrl.get().on(), alt: iv.alt.get().on() };
        if m != Mods::NONE {
            iv.ctrl.set(iv.ctrl.get().used());
            iv.alt.set(iv.alt.get().used());
            iv.tapped_latch.set(None);
            self.show_latches();
        }
        m
    }

    fn show_latches(&self) {
        let iv = self.ivars();
        for (a, b) in iv.latch_buttons.borrow().iter() {
            let latch = if *a == Action::LatchCtrl { iv.ctrl.get() } else { iv.alt.get() };
            b.setBackgroundColor(Some(&color(match latch {
                Latch::Off => super::terminal::KEY,
                Latch::Once => CURSOR,
                Latch::Locked => (0xc0, 0x7a, 0x20),
            })));
            let state = match latch {
                Latch::Off => "off",
                Latch::Once => "on for the next key",
                Latch::Locked => "locked",
            };
            b.setAccessibilityValue(Some(&ns(state)), self.mtm());
        }
    }

    /// Keys of an attached keyboard that UIKeyInput does not report.
    fn hardware_key(&self, k: &UIKey) -> bool {
        use UIKeyboardHIDUsage as U;
        let flags = k.modifierFlags();
        if flags.contains(UIKeyModifierFlags::Command) {
            return false;
        }
        let m = Mods {
            shift: flags.contains(UIKeyModifierFlags::Shift),
            alt: flags.contains(UIKeyModifierFlags::Alternate),
            ctrl: flags.contains(UIKeyModifierFlags::Control),
        };
        let key = match k.keyCode() {
            U::KeyboardUpArrow => Key::Up,
            U::KeyboardDownArrow => Key::Down,
            U::KeyboardLeftArrow => Key::Left,
            U::KeyboardRightArrow => Key::Right,
            U::KeyboardEscape => Key::Esc,
            U::KeyboardTab => Key::Tab,
            U::KeyboardHome => Key::Home,
            U::KeyboardEnd => Key::End,
            U::KeyboardPageUp => Key::PageUp,
            U::KeyboardPageDown => Key::PageDown,
            U::KeyboardDeleteForward => Key::Delete,
            U::KeyboardReturnOrEnter if m != Mods::NONE => Key::Enter,
            U::KeyboardDeleteOrBackspace if m != Mods::NONE => Key::Backspace,
            // Alt alone keeps typing the layout's own characters, such as é.
            _ if m.ctrl => {
                let c = k.charactersIgnoringModifiers().to_string();
                if c.chars().count() != 1 {
                    return false;
                }
                self.send(keys::text(&c, Mods { shift: false, ..m }));
                return true;
            }
            _ => return false,
        };
        self.press(key, m);
        true
    }

    fn scroll(&self, y: f64, at: (usize, usize)) {
        let iv = self.ivars();
        let total = iv.scrolled.get() + y;
        let height = iv.font.borrow().height;
        let out = self.with_client(|c| {
            let mut v = c.view();
            let steps = (total / height).trunc();
            iv.scrolled.set(total - steps * height);
            if steps == 0.0 { vec![] } else { render::scroll(&mut v.screen, steps as i32, at) }
        });
        // Not `send`, which would jump back to the end.
        if let Some(data) = out {
            iv.last_tap.set(None);
            self.with_client(|c| c.input(data));
        }
        self.setNeedsDisplay();
    }

    /// Keep scrolling after a flick, slowing down as other iOS views do. Flicking
    /// again the same way adds to the speed that was left.
    fn start_fling(&self, velocity: f64, at: (usize, usize)) {
        let left = self.ivars().glide.take();
        if velocity.abs() < 100.0 {
            return;
        }
        let mut v = if left * velocity > 0.0 { velocity + left } else { velocity };
        if !render::own_scrollback(self.mode()) {
            // Each row is a message the program must act on; more than it can
            // handle would keep it scrolling after the glide has stopped.
            let most = PROGRAM_ROWS * self.ivars().font.borrow().height;
            v = v.clamp(-most, most);
        }
        self.ivars().speed.set(v);
        let me = Weak::from(self);
        let t = timer(1.0 / 60.0, true, move |t| {
            let Some(me) = me.load() else { return t.invalidate() };
            let v = me.ivars().speed.get() * 0.967;
            me.ivars().speed.set(v);
            if v.abs() > 30.0 {
                me.scroll(v / 60.0, at);
            } else {
                me.stop_fling();
            }
        });
        *self.ivars().fling.borrow_mut() = Some(t);
    }

    /// Returns whether it was gliding.
    fn stop_fling(&self) -> bool {
        let t = self.ivars().fling.take();
        if let Some(t) = &t {
            t.invalidate();
        }
        t.is_some()
    }
}
