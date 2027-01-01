//! How the rows of the sidebar look.

use super::dialogs::{color, ns, rect};
use crate::rows::{Kind, Row};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{MainThreadMarker, MainThreadOnly, sel};
use objc2_app_kit::*;

const AMBER: (u8, u8, u8) = (0xf0, 0xb4, 0x40);
/// The side of a button's square.
const BUTTON: f64 = 18.0;
/// The room under a server's + for the line below it.
const SEPARATOR: f64 = 8.0;

pub fn height(row: &Row) -> f64 {
    match &row.kind {
        Kind::Server | Kind::FoundHeader => 28.0,
        Kind::Found(_) => 42.0,
        Kind::Session { .. } => 42.0,
        Kind::Note { retry: true, .. } => 64.0,
        Kind::Note { .. } => 24.0,
        // The button, then a line that ends the server's part of the list.
        Kind::Add => 26.0 + SEPARATOR,
    }
}

/// For names of sessions with something new to see.
fn bold_italic(size: f64) -> Retained<NSFont> {
    let bold = NSFont::boldSystemFontOfSize(size);
    let traits = NSFontDescriptorSymbolicTraits::TraitBold | NSFontDescriptorSymbolicTraits::TraitItalic;
    let both = bold.fontDescriptor().fontDescriptorWithSymbolicTraits(traits);
    NSFont::fontWithDescriptor_size(&both, size).unwrap_or(bold)
}

/// A borderless button showing an SF Symbol. Its action finds its row with
/// `rowForView:`.
fn button(
    mtm: MainThreadMarker,
    symbol: &str,
    label: &str,
    action: Sel,
    target: &AnyObject,
) -> Retained<NSButton> {
    let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(symbol), Some(&ns(label)));
    // SAFETY: the actions given take their sender, and the target is the
    // controller, which lives as long as the app.
    let b = unsafe {
        NSButton::buttonWithImage_target_action(&image.unwrap_or_default(), Some(target), Some(action), mtm)
    };
    b.setBordered(false);
    b.setToolTip(Some(&ns(label)));
    b.setContentTintColor(Some(&NSColor::secondaryLabelColor()));
    b
}

/// `target` gets the actions of the row's buttons.
pub fn view(mtm: MainThreadMarker, row: &Row, width: f64, target: &AnyObject) -> Retained<NSView> {
    let height = height(row);
    let cell = NSView::initWithFrame(NSView::alloc(mtm), rect(0.0, 0.0, width, height));
    // `y` is from the bottom.
    let label = |text: &str, y: f64, h: f64, font: &NSFont, c: &NSColor| {
        let l = NSTextField::labelWithString(&ns(text), mtm);
        l.setFrame(rect(2.0, y, width - 4.0, h));
        l.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
        l.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        l.setFont(Some(font));
        l.setTextColor(Some(c));
        cell.addSubview(&l);
        l
    };
    let small = NSFont::systemFontOfSize(11.0);
    let grey = NSColor::secondaryLabelColor();
    let amber = color(AMBER);
    match &row.kind {
        Kind::Server => {
            let l = label(&row.server, 4.0, 18.0, &NSFont::boldSystemFontOfSize(12.0), &grey);
            l.setAlignment(NSTextAlignment::Center);
        }
        Kind::FoundHeader => {
            let l = label("On this network", 4.0, 18.0, &NSFont::boldSystemFontOfSize(12.0), &grey);
            l.setAlignment(NSTextAlignment::Center);
        }
        Kind::Found(n) => {
            label(&n.name, 20.0, 18.0, &NSFont::systemFontOfSize(13.0), &NSColor::linkColor());
            label(&format!("Click to add, as {}", n.user), 4.0, 15.0, &small, &grey);
        }
        Kind::Session { name, detail, attention, unread, stale, .. } => {
            let (name, colour) = match (attention, stale) {
                (true, _) => (format!("◆ {name}"), amber.clone()),
                (false, true) => (name.clone(), grey.clone()),
                (false, false) => (name.clone(), NSColor::labelColor()),
            };
            let font = if *unread { bold_italic(13.0) } else { NSFont::systemFontOfSize(13.0) };
            let l = label(&name, 20.0, 18.0, &font, &colour);
            l.setFrame(rect(2.0, 20.0, width - 8.0 - BUTTON, 18.0));
            label(detail, 4.0, 15.0, &small, &grey);
            let end = button(mtm, "xmark.circle", "End session", sel!(endButton:), target);
            end.setFrame(rect(width - 4.0 - BUTTON, 20.0, BUTTON, BUTTON));
            end.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin);
            cell.addSubview(&end);
        }
        Kind::Note { text, retry } => {
            let l = label(text, 3.0, height - 6.0, &small, if *retry { &amber } else { &grey });
            if *retry {
                l.setMaximumNumberOfLines(4);
                l.setLineBreakMode(NSLineBreakMode::ByWordWrapping);
            }
            l.setToolTip(Some(&ns(text)));
        }
        Kind::Add => {
            let label = format!("New session on {}", row.server);
            let add = button(mtm, "plus.circle", &label, sel!(newSessionButton:), target);
            let above = SEPARATOR + (height - SEPARATOR - BUTTON) / 2.0;
            add.setFrame(rect((width - BUTTON) / 2.0, above, BUTTON, BUTTON));
            add.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewMinXMargin | NSAutoresizingMaskOptions::ViewMaxXMargin,
            );
            cell.addSubview(&add);
            let line = NSBox::initWithFrame(NSBox::alloc(mtm), rect(2.0, SEPARATOR / 2.0, width - 4.0, 1.0));
            line.setBoxType(NSBoxType::Separator);
            line.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
            cell.addSubview(&line);
        }
    }
    cell
}
