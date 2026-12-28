//! The screen of one session: terminal, compose box and row of extra keys.

use super::term::{TermView, copy};
use super::widgets::*;
use super::{app, terminal_changed};
use crate::client::{Client, Dial, Status};
use crate::keys::{self, Action, BarKey, Key, Mods};
use crate::render::Rgb;
use crate::servers::Server;
use crate::{ssh, term_info};
use objc2::rc::{Retained, Weak};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_core_foundation::{CGRect, CGSize};
use objc2_foundation::{NSArray, NSObjectProtocol, NSTimer};
use objc2_ui_kit::*;
use std::cell::{Cell, OnceCell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tether_core::proto::SessionId;
use tether_core::screen::{Size, clean};

pub const KEY: Rgb = (0x3a, 0x3c, 0x44);
const BAR: Rgb = (0x1f, 0x20, 0x26);
const BAR_HEIGHT: f64 = 46.0;
const COMPOSE_HEIGHT: f64 = 96.0;
const DEFAULT_FONT_SIZE: f64 = 12.0;

struct Parts {
    term: Retained<TermView>,
    banner: Retained<UILabel>,
    compose: Retained<UIView>,
    text: Retained<UITextView>,
    compose_height: Retained<NSLayoutConstraint>,
}

pub struct Ivars {
    server: Server,
    id: SessionId,
    name: String,
    claude: bool,
    parts: OnceCell<Parts>,
    composing: Cell<bool>,
    /// Goes up with each change of size, so only the last one is sent.
    resizes: Cell<u32>,
    /// A message such as "Copied" stays until then.
    toast_until: Cell<Option<Instant>>,
    clock: RefCell<Option<Retained<NSTimer>>>,
    closed: Cell<bool>,
}

define_class!(
    #[unsafe(super(UIViewController))]
    #[thread_kind = MainThreadOnly]
    #[name = "TetherTerminalController"]
    #[ivars = Ivars]
    pub struct TerminalController;

    unsafe impl NSObjectProtocol for TerminalController {}

    impl TerminalController {
        #[unsafe(method(viewDidLoad))]
        fn view_did_load(&self) {
            let _: () = unsafe { msg_send![super(self), viewDidLoad] };
            self.build();
        }

        #[unsafe(method(viewDidLayoutSubviews))]
        fn view_did_layout_subviews(&self) {
            let _: () = unsafe { msg_send![super(self), viewDidLayoutSubviews] };
            self.fit();
        }

        #[unsafe(method(viewDidAppear:))]
        fn view_did_appear(&self, animated: bool) {
            let _: () = unsafe { msg_send![super(self), viewDidAppear: animated] };
            // A shell wants typing. Claude Code is mostly read, so it starts
            // with the whole screen; a tap brings the keyboard.
            if !self.ivars().claude && !self.ivars().composing.get() {
                self.parts().term.becomeFirstResponder();
            }
            let me = Weak::from(self);
            let t = timer(1.0, true, move |t| match me.load() {
                Some(me) => me.show_status(),
                None => t.invalidate(),
            });
            if let Some(old) = self.ivars().clock.replace(Some(t)) {
                old.invalidate();
            }
        }

        #[unsafe(method(viewDidDisappear:))]
        fn view_did_disappear(&self, animated: bool) {
            let _: () = unsafe { msg_send![super(self), viewDidDisappear: animated] };
            if let Some(t) = self.ivars().clock.take() {
                t.invalidate();
            }
            if self.isMovingFromParentViewController() {
                self.ivars().closed.set(true);
                self.parts().term.set_client(None);
                let mut store = app().store.borrow_mut();
                let size = Some(self.parts().term.font_size());
                if store.font_size != size {
                    store.font_size = size;
                    // Losing this preference is not worth a message.
                    let _ = store.save();
                }
            }
        }
    }
);

define_class!(
    /// A scroll view that also scrolls when the swipe starts on a button, which
    /// is everywhere in this one.
    #[unsafe(super(UIScrollView))]
    #[thread_kind = MainThreadOnly]
    #[name = "TetherKeyRow"]
    struct KeyRow;

    impl KeyRow {
        #[unsafe(method(touchesShouldCancelInContentView:))]
        fn touches_should_cancel(&self, _: &UIView) -> bool {
            true
        }
    }
);

impl KeyRow {
    fn new(mtm: MainThreadMarker) -> Retained<KeyRow> {
        // SAFETY: the superclass's designated initialiser.
        unsafe { msg_send![Self::alloc(mtm), initWithFrame: CGRect::ZERO] }
    }
}

impl TerminalController {
    pub fn new(
        mtm: MainThreadMarker,
        server: Server,
        id: SessionId,
        name: String,
        claude: bool,
    ) -> Retained<TerminalController> {
        let this = Self::alloc(mtm).set_ivars(Ivars {
            server,
            id,
            name,
            claude,
            parts: OnceCell::new(),
            composing: Cell::new(false),
            resizes: Cell::new(0),
            toast_until: Cell::new(None),
            clock: RefCell::default(),
            closed: Cell::new(false),
        });
        // SAFETY: the superclass's designated initialiser; both may be nil.
        let this: Retained<Self> = unsafe {
            msg_send![super(this), initWithNibName: None::<&objc2_foundation::NSString>, bundle: None::<&objc2_foundation::NSBundle>]
        };
        *app().terminal.borrow_mut() = Weak::from_retained(&this);
        this
    }

    fn parts(&self) -> &Parts {
        self.ivars().parts.get().expect("the view is loaded")
    }

    /// An action that calls `f` on this controller while it exists.
    fn on(&self, title: &str, icon: &str, f: impl Fn(&TerminalController) + 'static) -> Retained<UIAction> {
        let me = Weak::from(self);
        action(self.mtm(), title, icon, move || {
            if let Some(me) = me.load() {
                f(&me);
            }
        })
    }

    fn build(&self) {
        let mtm = self.mtm();
        let root = self.view().expect("a loaded view");
        root.setBackgroundColor(Some(&color(BAR)));
        self.navigationItem().setLargeTitleDisplayMode(UINavigationItemLargeTitleDisplayMode::Never);
        self.setTitle(Some(&ns(&clean(&self.ivars().name, 64))));
        let options = menu(
            mtm,
            vec![
                self.on("Rename", "pencil", |me| me.rename()),
                self.on("Copy screen", "doc.on.doc", |me| me.copy_screen()),
                self.on("Larger text", "textformat.size.larger", |me| me.zoom(1.0)),
                self.on("Smaller text", "textformat.size.smaller", |me| me.zoom(-1.0)),
            ],
        );
        let item = UIBarButtonItem::initWithImage_menu(
            UIBarButtonItem::alloc(mtm),
            symbol("ellipsis.circle").as_deref(),
            Some(&options),
        );
        item.setAccessibilityLabel(Some(&ns("Session options")), mtm);
        self.navigationItem().setRightBarButtonItem(Some(&item));

        let size = app().store.borrow().font_size.unwrap_or(DEFAULT_FONT_SIZE);
        let term = TermView::new(mtm, size, self.ivars().claude);
        let banner = UILabel::new(mtm);
        // SAFETY: a valid font, which the label keeps.
        unsafe { banner.setFont(Some(&UIFont::systemFontOfSize(13.0))) };
        banner.setTextAlignment(objc2_ui_kit::NSTextAlignment::Center);
        banner.setNumberOfLines(0);
        banner.setHidden(true);
        let (compose, text) = self.build_compose();
        let bar = self.build_bar(&term);

        for v in [&**term, &**banner, &*compose, &*bar] {
            v.setTranslatesAutoresizingMaskIntoConstraints(false);
            root.addSubview(v);
        }
        let safe = root.safeAreaLayoutGuide();
        let compose_height = compose.heightAnchor().constraintEqualToConstant(0.0);
        let mut c = vec![
            term.topAnchor().constraintEqualToAnchor(&safe.topAnchor()),
            term.bottomAnchor().constraintEqualToAnchor(&compose.topAnchor()),
            compose.bottomAnchor().constraintEqualToAnchor(&bar.topAnchor()),
            compose_height.clone(),
            // Follows the keyboard, and sits at the bottom without it: escape
            // and the arrows are useful then too.
            bar.bottomAnchor().constraintEqualToAnchor(&root.keyboardLayoutGuide().topAnchor()),
            bar.heightAnchor().constraintEqualToConstant(BAR_HEIGHT),
            banner.topAnchor().constraintEqualToAnchor(&term.topAnchor()),
        ];
        for v in [&**term, &**banner, &*compose, &*bar] {
            c.push(v.leadingAnchor().constraintEqualToAnchor(&safe.leadingAnchor()));
            c.push(v.trailingAnchor().constraintEqualToAnchor(&safe.trailingAnchor()));
        }
        NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&c), mtm);

        let me = Weak::from(self);
        term.on_toast(move |t| {
            if let Some(me) = me.load() {
                me.toast(t);
            }
        });
        let _ = self.ivars().parts.set(Parts { term, banner, compose, text, compose_height });
    }

    /// A box for writing prose, with everything the terminal turns off:
    /// autocorrect, capitals, dictation, other scripts, and moving the cursor.
    fn build_compose(&self) -> (Retained<UIView>, Retained<UITextView>) {
        let mtm = self.mtm();
        let panel = UIView::new(mtm);
        panel.setClipsToBounds(true);
        let text = UITextView::new(mtm);
        text.setFont(Some(&UIFont::systemFontOfSize(16.0)));
        text.setBackgroundColor(Some(&color(KEY)));
        text.layer().setCornerRadius(8.0);
        text.setKeyboardAppearance(UIKeyboardAppearance::Dark);
        plain_punctuation(&*text);
        text.setAccessibilityLabel(Some(&ns("Compose")), mtm);
        let send = self.text_button("Send", |me| me.submit(true));
        let insert = self.text_button("Insert", |me| me.submit(false));
        insert.setAccessibilityHint(Some(&ns("Types the text without pressing Return")), mtm);
        for v in [&***text, &***send, &***insert] {
            v.setTranslatesAutoresizingMaskIntoConstraints(false);
            panel.addSubview(v);
        }
        let c = [
            text.topAnchor().constraintEqualToAnchor_constant(&panel.topAnchor(), 6.0),
            text.heightAnchor().constraintEqualToConstant(COMPOSE_HEIGHT - 10.0),
            text.leadingAnchor().constraintEqualToAnchor_constant(&panel.leadingAnchor(), 8.0),
            text.trailingAnchor().constraintEqualToAnchor_constant(&send.leadingAnchor(), -8.0),
            send.trailingAnchor().constraintEqualToAnchor_constant(&panel.trailingAnchor(), -8.0),
            send.widthAnchor().constraintEqualToConstant(64.0),
            send.heightAnchor().constraintEqualToConstant(40.0),
            send.topAnchor().constraintEqualToAnchor(&text.topAnchor()),
            insert.trailingAnchor().constraintEqualToAnchor(&send.trailingAnchor()),
            insert.widthAnchor().constraintEqualToConstant(64.0),
            insert.heightAnchor().constraintEqualToConstant(40.0),
            insert.bottomAnchor().constraintEqualToAnchor(&text.bottomAnchor()),
        ];
        NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&c), mtm);
        (panel, text)
    }

    fn text_button(&self, title: &str, f: impl Fn(&TerminalController) + 'static) -> Retained<UIButton> {
        let b = UIButton::buttonWithType(UIButtonType::System, self.mtm());
        b.setTitle_forState(Some(&ns(title)), UIControlState::Normal);
        b.addAction_forControlEvents(&self.on("", "", f), UIControlEvents::TouchUpInside);
        b
    }

    /// The keys iOS lacks, scrolling sideways, with two fixed at the right.
    fn build_bar(&self, term: &Retained<TermView>) -> Retained<UIView> {
        let mtm = self.mtm();
        let bar = UIView::new(mtm);
        let scroll = KeyRow::new(mtm);
        scroll.setShowsHorizontalScrollIndicator(false);
        scroll.setAlwaysBounceHorizontal(true);
        let mut x = 6.0;
        for k in keys::bar(self.ivars().claude) {
            let b = self.key_button(k, term);
            let width = if k.label.chars().count() > 2 { 50.0 } else { 40.0 };
            b.setFrame(CGRect::new(
                objc2_core_foundation::CGPoint::new(x, 5.0),
                CGSize::new(width, BAR_HEIGHT - 10.0),
            ));
            scroll.addSubview(&b);
            x += width + 5.0;
        }
        scroll.setContentSize(CGSize::new(x, BAR_HEIGHT));
        let fixed = |icon: &str, name: &str, f: fn(&TerminalController)| {
            let b = UIButton::buttonWithType(UIButtonType::System, mtm);
            b.setImage_forState(symbol(icon).as_deref(), UIControlState::Normal);
            b.setAccessibilityLabel(Some(&ns(name)), mtm);
            b.addAction_forControlEvents(&self.on("", "", f), UIControlEvents::TouchUpInside);
            b
        };
        let write = fixed("square.and.pencil", "Compose", |me| me.toggle_compose());
        let keyboard = fixed("keyboard", "Show or hide keyboard", |me| me.toggle_keyboard());
        for v in [&**scroll, &***write, &***keyboard] {
            v.setTranslatesAutoresizingMaskIntoConstraints(false);
            bar.addSubview(v);
        }
        let mut c = vec![
            scroll.leadingAnchor().constraintEqualToAnchor(&bar.leadingAnchor()),
            scroll.trailingAnchor().constraintEqualToAnchor(&write.leadingAnchor()),
            write.trailingAnchor().constraintEqualToAnchor(&keyboard.leadingAnchor()),
            keyboard.trailingAnchor().constraintEqualToAnchor(&bar.trailingAnchor()),
            write.widthAnchor().constraintEqualToConstant(44.0),
            keyboard.widthAnchor().constraintEqualToConstant(48.0),
        ];
        for v in [&**scroll, &***write, &***keyboard] {
            c.push(v.topAnchor().constraintEqualToAnchor(&bar.topAnchor()));
            c.push(v.bottomAnchor().constraintEqualToAnchor(&bar.bottomAnchor()));
        }
        NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&c), mtm);
        bar
    }

    /// Acts on release, so that a swipe along the row presses nothing. Keys
    /// that repeat start doing so when held.
    fn key_button(&self, k: BarKey, term: &Retained<TermView>) -> Retained<UIButton> {
        let mtm = self.mtm();
        let b = UIButton::buttonWithType(UIButtonType::System, mtm);
        b.setTitle_forState(Some(&ns(k.label)), UIControlState::Normal);
        b.setTitleColor_forState(Some(&UIColor::labelColor()), UIControlState::Normal);
        b.setBackgroundColor(Some(&color(KEY)));
        b.layer().setCornerRadius(6.0);
        b.setAccessibilityLabel(Some(&ns(k.name)), mtm);
        if matches!(k.action, Action::LatchCtrl | Action::LatchAlt) {
            term.track_latch(k.action, b.clone());
        }
        let press = {
            let term = Weak::from_retained(term);
            move || {
                if let Some(t) = term.load() {
                    UISelectionFeedbackGenerator::new(t.mtm()).selectionChanged();
                    t.perform(k.action);
                }
            }
        };
        let repeating: Rc<RefCell<Option<Retained<NSTimer>>>> = Rc::default();
        let repeated = Rc::new(Cell::new(false));
        if k.repeats() {
            let (repeating, repeated, press) = (repeating.clone(), repeated.clone(), press.clone());
            let down = action(mtm, "", "", move || {
                repeated.set(false);
                let (repeated, press, ticks) = (repeated.clone(), press.clone(), Cell::new(0));
                let t = timer(0.08, true, move |_| {
                    ticks.set(ticks.get() + 1);
                    // After about 0.4 s, some twelve times a second.
                    if ticks.get() >= 5 {
                        repeated.set(true);
                        press();
                    }
                });
                if let Some(old) = repeating.replace(Some(t)) {
                    old.invalidate();
                }
            });
            b.addAction_forControlEvents(&down, UIControlEvents::TouchDown);
        }
        let stop = move || {
            if let Some(t) = repeating.take() {
                t.invalidate();
            }
        };
        let stop2 = stop.clone();
        let up = action(mtm, "", "", move || {
            stop();
            if !repeated.replace(false) {
                press();
            }
        });
        b.addAction_forControlEvents(&up, UIControlEvents::TouchUpInside);
        let cancel = action(mtm, "", "", stop2);
        b.addAction_forControlEvents(&cancel, UIControlEvents::TouchUpOutside | UIControlEvents::TouchCancel);
        b
    }

    /// Start once the size is known, and follow it from then on.
    fn fit(&self) {
        let term = &self.parts().term;
        let size = term.fitting();
        if self.ivars().closed.get() || size.cols < 2 || size.rows < 2 || size == term.size() {
            return;
        }
        if term.with_client(|_| ()).is_none() {
            term.set_size(size);
            term.set_client(Some(self.connect(size)));
            return self.show_status();
        }
        // The keyboard slides in over many layouts. Programs redraw on every
        // change of size, so tell them once, at the end.
        let n = self.ivars().resizes.get() + 1;
        self.ivars().resizes.set(n);
        self.later(0.12, move |me| {
            if me.ivars().resizes.get() == n {
                let term = &me.parts().term;
                let size = term.fitting();
                if size.cols >= 2 && size.rows >= 2 {
                    term.set_size(size);
                    term.with_client(|c| c.resize(size));
                    term.setNeedsDisplay();
                }
            }
        });
    }

    fn connect(&self, size: Size) -> Client {
        let iv = self.ivars();
        let (server, key) = (iv.server.clone(), app().key.clone());
        let dial: Dial = Arc::new(move || {
            let (server, key) = (server.clone(), key.clone());
            Box::pin(async move { ssh::connect(&server, &key).await })
        });
        Client::start(app().rt.handle(), dial, iv.id, iv.name.clone(), size, term_info(), terminal_changed())
    }

    fn later(&self, secs: f64, f: impl Fn(&TerminalController) + 'static) {
        let me = Weak::from(self);
        timer(secs, false, move |_| {
            if let Some(me) = me.load() {
                f(&me);
            }
        });
    }

    /// Something changed in the session.
    pub fn refresh(&self) {
        let Some(parts) = self.ivars().parts.get() else { return };
        parts.term.setNeedsDisplay();
        let news = parts.term.with_client(|c| {
            let mut v = c.view();
            (clean(&v.name, 64), v.status.clone(), v.clipboard.take(), v.notice.take())
        });
        let Some((name, status, clipboard, notice)) = news else { return };
        self.setTitle(Some(&ns(&name)));
        if let Some(text) = clipboard {
            copy(&text);
            self.toast("Copied");
        }
        if let Some(n) = notice {
            tell(self, "Tether", &n);
        }
        if matches!(status, Status::Ended { before: false, .. }) {
            if let Some(nav) = self.navigationController() {
                nav.popViewControllerAnimated(true);
            }
            return;
        }
        self.show_status();
    }

    fn show_status(&self) {
        let parts = self.parts();
        let status = parts.term.with_client(|c| {
            let v = c.view();
            (v.status.clone(), v.unsent)
        });
        let Some((status, unsent)) = status else { return };
        let name = &self.ivars().server.name;
        let text = match status {
            Status::Live => None,
            Status::Connecting => Some(format!("Connecting to {name}…")),
            // Short drops heal without a notice.
            Status::Lost { since, .. } if since.elapsed().as_millis() < 800 => None,
            Status::Lost { since, error } => {
                let queued = match unsent {
                    0 => String::new(),
                    n => format!("\n{n} bytes typed will be sent"),
                };
                Some(format!("Reconnecting to {name} ({}s){queued}\n{error}", since.elapsed().as_secs()))
            }
            Status::Ended { code, .. } => Some(format!("This session has ended (exit code {code}).")),
            Status::Failed(e) => Some(e),
        };
        match text {
            Some(t) => self.banner(&t, (0xe5, 0xc0, 0x7b)),
            None if self.ivars().toast_until.get().is_some_and(|t| Instant::now() < t) => {}
            None => parts.banner.setHidden(true),
        }
    }

    fn banner(&self, text: &str, back: Rgb) {
        let b = &self.parts().banner;
        b.setText(Some(&ns(text)));
        text_color(b, &UIColor::blackColor());
        b.setBackgroundColor(Some(&color(back)));
        b.setHidden(false);
    }

    fn toast(&self, text: &str) {
        self.banner(text, (0x8c, 0xc5, 0x70));
        self.ivars().toast_until.set(Some(Instant::now() + Duration::from_secs(1)));
        self.later(1.1, |me| me.show_status());
    }

    pub fn wake(&self) {
        if let Some(p) = self.ivars().parts.get() {
            p.term.with_client(|c| c.wake());
        }
    }

    fn zoom(&self, by: f64) {
        let term = &self.parts().term;
        term.set_font_size(term.font_size() + by);
    }

    fn toggle_keyboard(&self) {
        let p = self.parts();
        if p.term.isFirstResponder() || p.text.isFirstResponder() {
            p.term.resignFirstResponder();
            p.text.resignFirstResponder();
        } else if self.ivars().composing.get() {
            p.text.becomeFirstResponder();
        } else {
            p.term.becomeFirstResponder();
        }
    }

    /// Closing keeps the draft.
    fn toggle_compose(&self) {
        let p = self.parts();
        let on = !self.ivars().composing.get();
        self.ivars().composing.set(on);
        p.compose_height.setConstant(if on { COMPOSE_HEIGHT } else { 0.0 });
        p.compose.setHidden(!on);
        if on {
            p.text.becomeFirstResponder();
        } else {
            p.term.becomeFirstResponder();
        }
    }

    fn submit(&self, enter: bool) {
        let p = self.parts();
        let text = p.text.text().to_string();
        p.text.setText(Some(&ns("")));
        if !text.is_empty() {
            p.term.paste(&text);
        }
        if enter {
            // Programs may take a Return right behind a paste as part of it.
            self.later(0.1, |me| me.parts().term.press(Key::Enter, Mods::NONE));
        }
    }

    fn copy_screen(&self) {
        let text = self.parts().term.with_client(|c| {
            let v = c.view();
            let top = -(v.screen.grid().display_offset() as i32);
            let size = v.screen.size();
            crate::render::selected_text(
                &v.screen,
                (top, 0),
                (top + size.rows as i32 - 1, size.cols as usize),
            )
        });
        if let Some(t) = text {
            copy(t.trim_end());
            self.toast("Copied");
        }
    }

    fn rename(&self) {
        let name = self.parts().term.with_client(|c| c.view().name.clone()).unwrap_or_default();
        let me = Weak::from(self);
        let field = Field { text: name, ..Field::new("Name", Kind::Literal) };
        prompt(self, "Rename session", "", vec![field], "Rename", move |t| {
            if let Some(me) = me.load() {
                me.parts().term.with_client(|c| c.rename(t.concat()));
            }
        });
    }
}
