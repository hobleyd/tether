//! How the rows of the sidebar look.

use super::dialogs::{color, ns, rect};
use crate::rows::{Kind, Row};
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::*;

const AMBER: (u8, u8, u8) = (0xf0, 0xb4, 0x40);

pub fn height(row: &Row) -> f64 {
    match &row.kind {
        Kind::Server => 28.0,
        Kind::Session { .. } => 42.0,
        Kind::Note { retry: true, .. } => 64.0,
        Kind::Note { .. } => 24.0,
    }
}

pub fn view(mtm: MainThreadMarker, row: &Row, width: f64) -> Retained<NSView> {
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
            label(&row.server, 4.0, 18.0, &NSFont::boldSystemFontOfSize(12.0), &grey);
        }
        Kind::Session { name, detail, attention, stale, .. } => {
            let (name, colour) = match (attention, stale) {
                (true, _) => (format!("◆ {name}"), amber.clone()),
                (false, true) => (name.clone(), grey.clone()),
                (false, false) => (name.clone(), NSColor::labelColor()),
            };
            label(&name, 20.0, 18.0, &NSFont::systemFontOfSize(13.0), &colour);
            label(detail, 4.0, 15.0, &small, &grey);
        }
        Kind::Note { text, retry } => {
            let l = label(text, 3.0, height - 6.0, &small, if *retry { &amber } else { &grey });
            if *retry {
                l.setMaximumNumberOfLines(4);
                l.setLineBreakMode(NSLineBreakMode::ByWordWrapping);
            }
            l.setToolTip(Some(&ns(text)));
        }
    }
    cell
}
