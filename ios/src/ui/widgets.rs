//! Small helpers over UIKit: colours, menus and prompts.

use crate::render::Rgb;
use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_foundation::{NSArray, NSRunLoop, NSRunLoopCommonModes, NSString, NSTimer};
use objc2_ui_kit::*;
use std::cell::RefCell;
use std::ptr::NonNull;
use std::rc::Rc;

pub fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

pub fn color((r, g, b): Rgb) -> Retained<UIColor> {
    let f = |v: u8| v as f64 / 255.0;
    UIColor::colorWithRed_green_blue_alpha(f(r), f(g), f(b), 1.0)
}

pub fn text_color(l: &UILabel, c: &UIColor) {
    // SAFETY: a valid colour, which the label keeps.
    unsafe { l.setTextColor(Some(c)) };
}

/// Call `f` after `secs`, or every `secs`. Keeps going while a finger scrolls,
/// which the default run loop mode does not.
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

pub fn symbol(name: &str) -> Option<Retained<UIImage>> {
    UIImage::systemImageNamed(&ns(name))
}

pub fn action(mtm: MainThreadMarker, title: &str, icon: &str, f: impl Fn() + 'static) -> Retained<UIAction> {
    let block = RcBlock::new(move |_: NonNull<UIAction>| f());
    // SAFETY: UIKit copies the block and calls it on the main thread.
    unsafe {
        UIAction::actionWithTitle_image_identifier_handler(
            &ns(title),
            (!icon.is_empty()).then(|| symbol(icon)).flatten().as_deref(),
            None,
            RcBlock::as_ptr(&block),
            mtm,
        )
    }
}

pub fn destructive(a: Retained<UIAction>) -> Retained<UIAction> {
    a.setAttributes(UIMenuElementAttributes::Destructive);
    a
}

pub fn menu(mtm: MainThreadMarker, items: Vec<Retained<UIAction>>) -> Retained<UIMenu> {
    let items: Vec<Retained<UIMenuElement>> = items.into_iter().map(Retained::into_super).collect();
    UIMenu::menuWithChildren(&NSArray::from_retained_slice(&items), mtm)
}

/// What a text field is for, which decides how its keyboard behaves.
#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    /// Names, paths and commands: typed exactly, nothing corrected.
    Literal,
    /// `user@host`: has @ and . on the first page of the keyboard.
    Address,
    Password,
}

pub struct Field {
    pub hint: &'static str,
    pub text: String,
    pub kind: Kind,
}

impl Field {
    pub fn new(hint: &'static str, kind: Kind) -> Field {
        Field { hint, text: String::new(), kind }
    }
}

/// Stop iOS from changing what is typed.
pub fn literal(f: &(impl UITextInputTraits + objc2::Message)) {
    f.setAutocapitalizationType(UITextAutocapitalizationType::None);
    f.setAutocorrectionType(UITextAutocorrectionType::No);
    f.setSpellCheckingType(UITextSpellCheckingType::No);
    f.setInlinePredictionType(UITextInlinePredictionType::No);
    plain_punctuation(f);
}

/// Curly quotes and long dashes break commands and code.
pub fn plain_punctuation(f: &(impl UITextInputTraits + objc2::Message)) {
    f.setSmartQuotesType(UITextSmartQuotesType::No);
    f.setSmartDashesType(UITextSmartDashesType::No);
    f.setSmartInsertDeleteType(UITextSmartInsertDeleteType::No);
}

fn alert(mtm: MainThreadMarker, title: &str, message: &str) -> Retained<UIAlertController> {
    UIAlertController::alertControllerWithTitle_message_preferredStyle(
        Some(&ns(title)),
        (!message.is_empty()).then(|| ns(message)).as_deref(),
        UIAlertControllerStyle::Alert,
        mtm,
    )
}

fn button(
    mtm: MainThreadMarker,
    title: &str,
    style: UIAlertActionStyle,
    f: impl Fn() + 'static,
) -> Retained<UIAlertAction> {
    let block = RcBlock::new(move |_: NonNull<UIAlertAction>| f());
    UIAlertAction::actionWithTitle_style_handler(Some(&ns(title)), style, Some(&block), mtm)
}

fn present(on: &UIViewController, a: &UIAlertController) {
    // Something may already be showing, such as an earlier message.
    let top = on.navigationController().map(Retained::into_super);
    let mut top = top.unwrap_or_else(|| on.retain_self());
    while let Some(next) = top.presentedViewController().filter(|n| !n.isBeingDismissed()) {
        top = next;
    }
    top.presentViewController_animated_completion(a, true, None);
}

trait RetainSelf {
    fn retain_self(&self) -> Retained<UIViewController>;
}
impl RetainSelf for UIViewController {
    fn retain_self(&self) -> Retained<UIViewController> {
        objc2::Message::retain(self)
    }
}

pub fn tell(on: &UIViewController, title: &str, message: &str) {
    let mtm = MainThreadMarker::from(on);
    let a = alert(mtm, title, message);
    a.addAction(&button(mtm, "OK", UIAlertActionStyle::Default, || {}));
    present(on, &a);
}

pub type Answer = (&'static str, UIAlertActionStyle, Box<dyn Fn()>);

/// Ask with one main answer, and possibly others beside Cancel.
pub fn choose(on: &UIViewController, title: &str, message: &str, answers: Vec<Answer>) {
    let mtm = MainThreadMarker::from(on);
    let a = alert(mtm, title, message);
    for (label, style, f) in answers {
        a.addAction(&button(mtm, label, style, f));
    }
    a.addAction(&button(mtm, "Cancel", UIAlertActionStyle::Cancel, || {}));
    present(on, &a);
}

pub fn confirm(
    on: &UIViewController,
    title: &str,
    message: &str,
    label: &'static str,
    then: impl Fn() + 'static,
) {
    choose(on, title, message, vec![(label, UIAlertActionStyle::Destructive, Box::new(then))]);
}

/// Ask for some text. `then` gets one string per field.
pub fn prompt(
    on: &UIViewController,
    title: &str,
    message: &str,
    fields: Vec<Field>,
    label: &str,
    then: impl Fn(Vec<String>) + 'static,
) {
    prompt_or(on, title, message, fields, vec![(label, Box::new(then))]);
}

pub type Submit<'a> = (&'a str, Box<dyn Fn(Vec<String>)>);

/// Ask for some text, with several things to do with it. The first is the main one.
pub fn prompt_or(
    on: &UIViewController,
    title: &str,
    message: &str,
    fields: Vec<Field>,
    answers: Vec<Submit>,
) {
    let mtm = MainThreadMarker::from(on);
    let a = alert(mtm, title, message);
    let inputs: Rc<RefCell<Vec<Retained<UITextField>>>> = Rc::default();
    for field in fields {
        let inputs = inputs.clone();
        let block = RcBlock::new(move |f: NonNull<UITextField>| {
            // SAFETY: UIKit passes a valid field.
            let f = unsafe { f.as_ref() };
            f.setPlaceholder(Some(&ns(field.hint)));
            f.setText(Some(&ns(&field.text)));
            f.setClearButtonMode(UITextFieldViewMode::WhileEditing);
            literal(f);
            match field.kind {
                Kind::Literal => {}
                Kind::Address => f.setKeyboardType(UIKeyboardType::EmailAddress),
                Kind::Password => f.setSecureTextEntry(true),
            }
            inputs.borrow_mut().push(objc2::Message::retain(f));
        });
        a.addTextFieldWithConfigurationHandler(Some(&block));
    }
    a.addAction(&button(mtm, "Cancel", UIAlertActionStyle::Cancel, || {}));
    for (i, (label, then)) in answers.into_iter().enumerate() {
        let inputs = inputs.clone();
        let b = button(mtm, label, UIAlertActionStyle::Default, move || {
            // Taking them also ends the cycle of alert, action and fields.
            let fields = inputs.take();
            then(fields.iter().map(|f| f.text().map(|t| t.to_string()).unwrap_or_default()).collect());
        });
        a.addAction(&b);
        if i == 0 {
            a.setPreferredAction(Some(&b));
        }
    }
    present(on, &a);
}
