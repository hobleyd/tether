//! The menu bar.

use super::dialogs::ns;
use objc2::rc::Retained;
use objc2::runtime::Sel;
use objc2::{MainThreadMarker, MainThreadOnly, sel};
use objc2_app_kit::{NSApplication, NSEventModifierFlags as Flags, NSMenu, NSMenuItem};

/// An item whose action goes to whatever has the focus, and at last to the
/// controller, which is the app's delegate.
pub fn item(
    mtm: MainThreadMarker,
    title: &str,
    action: Sel,
    key: &str,
    flags: Flags,
) -> Retained<NSMenuItem> {
    // SAFETY: every action used takes the sender, as actions do.
    let i = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &ns(title),
            Some(action),
            &ns(key),
        )
    };
    i.setKeyEquivalentModifierMask(flags);
    i
}

pub fn build(mtm: MainThreadMarker) {
    const CMD: Flags = Flags::Command;
    let shifted = CMD | Flags::Shift;
    let plain = |title: &str, action, key: &str| item(mtm, title, action, key, CMD);
    let line = || NSMenuItem::separatorItem(mtm);
    let bar = NSMenu::new(mtm);
    let add = |title: &str, items: Vec<Retained<NSMenuItem>>| {
        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &ns(title));
        items.iter().for_each(|i| menu.addItem(i));
        let top = NSMenuItem::new(mtm);
        top.setSubmenu(Some(&menu));
        bar.addItem(&top);
        menu
    };
    add(
        "Tether",
        vec![
            plain("About Tether", sel!(orderFrontStandardAboutPanel:), ""),
            line(),
            plain("Hide Tether", sel!(hide:), "h"),
            item(mtm, "Hide Others", sel!(hideOtherApplications:), "h", CMD | Flags::Option),
            plain("Show All", sel!(unhideAllApplications:), ""),
            line(),
            plain("Quit Tether", sel!(terminate:), "q"),
        ],
    );
    add(
        "Session",
        vec![
            plain("New Session…", sel!(newSession:), "n"),
            plain("Rename Session…", sel!(renameSession:), ""),
            plain("End Session…", sel!(endSession:), ""),
            line(),
            item(mtm, "Next Session", sel!(nextSession:), "]", shifted),
            item(mtm, "Previous Session", sel!(previousSession:), "[", shifted),
            line(),
            plain("Reconnect", sel!(reconnect:), "r"),
        ],
    );
    add(
        "Server",
        vec![
            item(mtm, "Add Server…", sel!(addServer:), "n", shifted),
            plain("Remove Server…", sel!(removeServer:), ""),
        ],
    );
    add(
        "Edit",
        vec![
            plain("Copy", sel!(copy:), "c"),
            plain("Paste", sel!(paste:), "v"),
            plain("Select All", sel!(selectAll:), "a"),
            line(),
            plain("Use Option as Meta Key", sel!(toggleOptionIsMeta:), ""),
        ],
    );
    let view = add(
        "View",
        vec![
            plain("Bigger", sel!(biggerText:), "+"),
            plain("Smaller", sel!(smallerText:), "-"),
            plain("Default Size", sel!(defaultText:), "0"),
            line(),
            item(mtm, "Show or Hide Sidebar", sel!(toggleSidebar:), "s", CMD | Flags::Control),
            item(mtm, "Enter or Leave Full Screen", sel!(toggleFullScreen:), "f", CMD | Flags::Control),
        ],
    );
    let windows = add(
        "Window",
        vec![
            plain("Minimize", sel!(performMiniaturize:), "m"),
            plain("Zoom", sel!(performZoom:), ""),
            plain("Close", sel!(performClose:), "w"),
        ],
    );
    // The same key as + without Shift, on many keyboards.
    let bigger = plain("Bigger", sel!(biggerText:), "=");
    bigger.setHidden(true);
    bigger.setAllowsKeyEquivalentWhenHidden(true);
    view.addItem(&bigger);
    let app = NSApplication::sharedApplication(mtm);
    app.setMainMenu(Some(&bar));
    app.setWindowsMenu(Some(&windows));
}
