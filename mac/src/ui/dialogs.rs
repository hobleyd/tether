//! Small helpers over AppKit, and questions to the user. The questions wait for
//! the answer while the rest of the app carries on, so nothing may be borrowed
//! across them.

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::*;
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSRunLoop, NSRunLoopCommonModes, NSString, NSTimer};
use std::ptr::NonNull;
use tether_core::render::Rgb;

pub fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

pub fn color((r, g, b): Rgb) -> Retained<NSColor> {
    let f = |v: u8| v as f64 / 255.0;
    NSColor::colorWithSRGBRed_green_blue_alpha(f(r), f(g), f(b), 1.0)
}

pub fn rect(x: f64, y: f64, w: f64, h: f64) -> CGRect {
    CGRect::new(CGPoint::new(x, y), CGSize::new(w, h))
}

/// Call `f` after `secs`, or every `secs`, also while a menu or question is open.
pub fn timer(secs: f64, repeats: bool, f: impl Fn(&NSTimer) + 'static) -> Retained<NSTimer> {
    // SAFETY: the timer passed in is valid, and the block runs on this thread's
    // run loop, so it need not be sendable.
    unsafe {
        let block = RcBlock::new(move |t: NonNull<NSTimer>| f(t.as_ref()));
        let t = NSTimer::timerWithTimeInterval_repeats_block(secs, repeats, &block);
        NSRunLoop::currentRunLoop().addTimer_forMode(&t, NSRunLoopCommonModes);
        t
    }
}

fn alert(mtm: MainThreadMarker, title: &str, message: &str) -> Retained<NSAlert> {
    let a = NSAlert::new(mtm);
    a.setMessageText(&ns(title));
    a.setInformativeText(&ns(message));
    a
}

/// Show a message, once the caller is done. Waiting for the answer inside a
/// block of the main queue would hold up the rest of that queue, and with it
/// everything on screen.
pub fn tell(title: &str, message: &str) {
    let (title, message) = (title.to_owned(), message.to_owned());
    timer(0.0, false, move |_| {
        let mtm = MainThreadMarker::new().expect("timers run on the thread that made them");
        tell_now(mtm, &title, &message);
    });
}

pub fn tell_now(mtm: MainThreadMarker, title: &str, message: &str) {
    alert(mtm, title, message).runModal();
}

pub fn confirm(mtm: MainThreadMarker, title: &str, message: &str, label: &str) -> bool {
    let a = alert(mtm, title, message);
    a.addButtonWithTitle(&ns(label));
    a.addButtonWithTitle(&ns("Cancel"));
    a.runModal() == NSAlertFirstButtonReturn
}

pub enum Kind {
    Text,
    Secret,
    /// One of several, starting with the one at this index.
    Choice(Vec<String>, usize),
}

pub struct Field {
    pub label: &'static str,
    pub hint: &'static str,
    pub text: String,
    pub kind: Kind,
}

impl Field {
    pub fn new(label: &'static str, hint: &'static str) -> Field {
        Field { label, hint, text: String::new(), kind: Kind::Text }
    }
}

enum Input {
    Text(Retained<NSTextField>),
    Choice(Retained<NSPopUpButton>, Vec<String>),
}

/// Ask for some text. Returns one string per field, or `None` if cancelled.
pub fn prompt(
    mtm: MainThreadMarker,
    title: &str,
    message: &str,
    fields: Vec<Field>,
    label: &str,
) -> Option<Vec<String>> {
    const ROW: f64 = 32.0;
    const WIDTH: f64 = 340.0;
    let a = alert(mtm, title, message);
    let height = ROW * fields.len() as f64;
    let form = NSView::initWithFrame(NSView::alloc(mtm), rect(0.0, 0.0, WIDTH, height));
    let indent = if fields.iter().any(|f| !f.label.is_empty()) { 84.0 } else { 0.0 };
    let mut inputs = vec![];
    for (i, f) in fields.into_iter().enumerate() {
        let y = height - ROW * (i + 1) as f64;
        if !f.label.is_empty() {
            let l = NSTextField::labelWithString(&ns(f.label), mtm);
            l.setFrame(rect(0.0, y + 6.0, indent - 8.0, 18.0));
            l.setAlignment(NSTextAlignment::Right);
            form.addSubview(&l);
        }
        let at = rect(indent, y + 3.0, WIDTH - indent, 24.0);
        let text = match f.kind {
            Kind::Choice(names, selected) => {
                let b = NSPopUpButton::initWithFrame_pullsDown(NSPopUpButton::alloc(mtm), at, false);
                for n in &names {
                    b.addItemWithTitle(&ns(n));
                }
                b.selectItemAtIndex(selected as isize);
                form.addSubview(&b);
                inputs.push(Input::Choice(b, names));
                continue;
            }
            Kind::Text => NSTextField::initWithFrame(NSTextField::alloc(mtm), at),
            Kind::Secret => NSSecureTextField::initWithFrame(NSSecureTextField::alloc(mtm), at).into_super(),
        };
        text.setPlaceholderString(Some(&ns(f.hint)));
        text.setStringValue(&ns(&f.text));
        text.setAccessibilityLabel(Some(&ns(if f.label.is_empty() { title } else { f.label })));
        form.addSubview(&text);
        inputs.push(Input::Text(text));
    }
    a.setAccessoryView(Some(&form));
    a.addButtonWithTitle(&ns(label));
    a.addButtonWithTitle(&ns("Cancel"));
    let texts: Vec<_> =
        inputs.iter().filter_map(|i| if let Input::Text(t) = i { Some(t) } else { None }).collect();
    for pair in texts.windows(2) {
        // SAFETY: both fields belong to the form, which outlives their use.
        unsafe { pair[0].setNextKeyView(Some(pair[1])) };
    }
    a.layout();
    if let Some(first) = texts.first() {
        a.window().setInitialFirstResponder(Some(first));
    }
    if a.runModal() != NSAlertFirstButtonReturn {
        return None;
    }
    let read = |i: &Input| match i {
        Input::Text(t) => t.stringValue().to_string(),
        Input::Choice(b, names) => {
            names.get(b.indexOfSelectedItem().max(0) as usize).cloned().unwrap_or_default()
        }
    };
    Some(inputs.iter().map(read).collect())
}
