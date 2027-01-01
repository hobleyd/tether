//! The window: servers and their sessions at the left, one session at the right.

use super::dialogs::*;
use super::term::{TermView, context_menu, copy};
use super::{after, list_changed, menus, sidebar, terminal_changed};
use crate::rows::{self, Row};
use anyhow::{Context, Result, bail};
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, NSObject, ProtocolObject, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::*;
use objc2_foundation::{
    NSActivityOptions, NSArray, NSIndexSet, NSNotification, NSNotificationCenter, NSObjectProtocol,
    NSProcessInfo, NSUserDefaults,
};
use std::cell::{Cell, OnceCell, RefCell};
use std::ffi::CStr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tether::CLIENT_ENV;
use tether::config::{Config, LOCAL, Server};
use tether::manager::Manager;
use tether::nearby::{Browser, Nearby};
use tether::transport::{Target, check_with_askpass};
use tether_core::client::{Client, Dial, Status};
use tether_core::proto::{NewSession, Reply, Request, SessionId};
use tether_core::render::{Rgb, term_info};
use tether_core::screen::{TermInfo, clean};
use tokio::runtime::Runtime;

const DEFAULT_FONT_SIZE: f64 = 13.0;
const FONT_SIZE: &str = "FontSize";
const OPTION_IS_META: &str = "OptionIsMeta";
/// As `server:name`.
const LAST_SESSION: &str = "LastSession";
/// The toolbar's buttons: identifier, label, SF Symbol, action.
const BUTTONS: [(&str, &str, &str, &CStr); 5] = [
    ("au.com.sharpblue.tether.add-server", "Add Server", "externaldrive.badge.plus", c"addServer:"),
    ("au.com.sharpblue.tether.reconnect", "Reconnect", "arrow.clockwise", c"reconnect:"),
    ("au.com.sharpblue.tether.rename-session", "Rename Session", "pencil", c"renameSession:"),
    ("au.com.sharpblue.tether.end-session", "End Session", "xmark.circle", c"endSession:"),
    ("au.com.sharpblue.tether.new-session", "New Session", "plus", c"newSession:"),
];
const YELLOW: Rgb = (0xe5, 0xc0, 0x7b);
const GREEN: Rgb = (0x8c, 0xc5, 0x70);

fn info() -> TermInfo {
    term_info(&format!("tether-mac {}", tether::VERSION))
}

struct Parts {
    window: Retained<NSWindow>,
    table: Retained<NSTableView>,
    term: Retained<TermView>,
    /// Over the top of the terminal: trouble with the connection, and "Copied".
    banner: Retained<NSTextField>,
    /// Instead of the terminal, while no session is shown.
    empty: Retained<NSTextField>,
}

pub struct Ivars {
    rt: Runtime,
    managers: RefCell<Vec<Arc<Manager>>>,
    browser: RefCell<Option<Browser>>,
    shown: RefCell<Vec<Row>>,
    parts: OnceCell<Parts>,
    /// The session at the right: its server and id.
    current: RefCell<Option<(String, SessionId)>>,
    /// The session shown when the app was last used, until it is listed or the
    /// user picks another.
    last: RefCell<Option<String>>,
    /// The row a context menu is open for.
    clicked: RefCell<Option<Row>>,
    /// While the table is reloaded its selection says nothing about the user.
    reloading: Cell<bool>,
    toast_until: Cell<Option<Instant>>,
    /// Keeps macOS from slowing the app down in the background, where it would
    /// lose connections.
    activity: RefCell<Option<Retained<ProtocolObject<dyn NSObjectProtocol>>>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "TetherController"]
    #[ivars = Ivars]
    pub struct Controller;

    unsafe impl NSObjectProtocol for Controller {}

    unsafe impl NSApplicationDelegate for Controller {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn launched(&self, _: &NSNotification) {
            self.build();
        }

        #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
        fn quit_with_window(&self, _: &NSApplication) -> bool {
            true
        }

        #[unsafe(method(applicationWillTerminate:))]
        fn quitting(&self, _: &NSNotification) {
            let Some(p) = self.ivars().parts.get() else { return };
            let unsent = p.term.with_client(|c| c.view().unsent).unwrap_or(0);
            p.term.set_client(None);
            // Leaving delivers what was typed last, if it gets the time.
            std::thread::sleep(Duration::from_millis(if unsent > 0 { 800 } else { 50 }));
        }
    }

    unsafe impl NSWindowDelegate for Controller {
        #[unsafe(method(windowDidBecomeKey:))]
        fn became_key(&self, _: &NSNotification) {
            if let Some(p) = self.ivars().parts.get() {
                p.term.focus_changed(true);
            }
        }

        #[unsafe(method(windowDidResignKey:))]
        fn resigned_key(&self, _: &NSNotification) {
            if let Some(p) = self.ivars().parts.get() {
                p.term.focus_changed(false);
            }
        }
    }

    unsafe impl NSControlTextEditingDelegate for Controller {}

    unsafe impl NSTableViewDataSource for Controller {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn row_count(&self, _: &NSTableView) -> isize {
            self.ivars().shown.borrow().len() as isize
        }
    }

    unsafe impl NSTableViewDelegate for Controller {
        #[unsafe(method_id(tableView:viewForTableColumn:row:))]
        fn row_view(
            &self,
            table: &NSTableView,
            _: Option<&NSTableColumn>,
            row: isize,
        ) -> Option<Retained<NSView>> {
            let row = self.row(row);
            row.map(|r| sidebar::view(self.mtm(), &r, table.bounds().size.width, self))
        }

        #[unsafe(method(tableView:heightOfRow:))]
        fn row_height(&self, _: &NSTableView, row: isize) -> f64 {
            self.row(row).map_or(20.0, |r| sidebar::height(&r))
        }

        #[unsafe(method(tableView:shouldSelectRow:))]
        fn selectable(&self, _: &NSTableView, row: isize) -> bool {
            self.row(row).is_some_and(|r| r.session().is_some())
        }

        #[unsafe(method(tableViewSelectionDidChange:))]
        fn selection_changed(&self, _: &NSNotification) {
            if self.ivars().reloading.get() {
                return;
            }
            let row = self.row(self.parts().table.selectedRow());
            if let Some((server, id)) = row.and_then(|r| Some((r.server.clone(), r.session()?)))
                && !self.is_current(&server, id)
            {
                self.open(&server, id);
            }
        }
    }

    unsafe impl NSToolbarDelegate for Controller {
        #[unsafe(method_id(toolbar:itemForItemIdentifier:willBeInsertedIntoToolbar:))]
        fn toolbar_item(
            &self,
            _: &NSToolbar,
            id: &NSToolbarItemIdentifier,
            _: bool,
        ) -> Option<Retained<NSToolbarItem>> {
            let id_str = id.to_string();
            BUTTONS.iter().find(|b| b.0 == id_str).map(|b| self.button(id, b.1, b.2, b.3))
        }

        #[unsafe(method_id(toolbarDefaultItemIdentifiers:))]
        fn default_items(&self, _: &NSToolbar) -> Retained<NSArray<NSToolbarItemIdentifier>> {
            toolbar_items()
        }

        #[unsafe(method_id(toolbarAllowedItemIdentifiers:))]
        fn allowed_items(&self, _: &NSToolbar) -> Retained<NSArray<NSToolbarItemIdentifier>> {
            toolbar_items()
        }
    }

    unsafe impl NSMenuDelegate for Controller {
        /// Fill the sidebar's context menu for the row that was clicked.
        #[unsafe(method(menuNeedsUpdate:))]
        fn fill_menu(&self, menu: &NSMenu) {
            menu.removeAllItems();
            let row = self.row(self.parts().table.clickedRow());
            let mtm = self.mtm();
            let add = |title: &str, action| {
                menu.addItem(&menus::item(mtm, title, action, "", NSEventModifierFlags::empty()));
            };
            match &row {
                Some(r) if r.session().is_some() => {
                    add("Rename…", sel!(renameClicked:));
                    add("End Session…", sel!(endClicked:));
                    menu.addItem(&NSMenuItem::separatorItem(mtm));
                }
                _ => {}
            }
            if let Some(r) = row.as_ref().filter(|r| !r.server.is_empty()) {
                add(&format!("New Session on {}…", r.server), sel!(newSessionOnClicked:));
                add("Reconnect", sel!(reconnectClicked:));
                if r.server != LOCAL {
                    add(&format!("Remove {}…", r.server), sel!(removeClicked:));
                }
                menu.addItem(&NSMenuItem::separatorItem(mtm));
            }
            add("Add Server…", sel!(addServer:));
            *self.ivars().clicked.borrow_mut() = row;
        }
    }

    unsafe impl NSMenuItemValidation for Controller {
        #[unsafe(method(validateMenuItem:))]
        fn validate(&self, item: &NSMenuItem) -> bool {
            if item.action() == Some(sel!(toggleOptionIsMeta:)) {
                let on = self.parts().term.option_is_meta();
                item.setState(if on { NSControlStateValueOn } else { NSControlStateValueOff });
            }
            self.enabled(item.action())
        }
    }

    unsafe impl NSToolbarItemValidation for Controller {
        #[unsafe(method(validateToolbarItem:))]
        fn validate_toolbar_item(&self, item: &NSToolbarItem) -> bool {
            self.enabled(item.action())
        }
    }

    impl Controller {
        /// Keeps the sidebar's one column as wide as what can be seen of it.
        #[unsafe(method(sidebarResized:))]
        fn sidebar_resized(&self, _: &NSNotification) {
            if let Some(p) = self.ivars().parts.get() {
                p.table.sizeLastColumnToFit();
            }
        }

        #[unsafe(method(didWake:))]
        fn did_wake(&self, _: &NSNotification) {
            // Connections are usually dead by now.
            self.parts().term.with_client(|c| c.wake());
            self.ivars().managers.borrow().iter().for_each(|m| m.refresh());
        }

        #[unsafe(method(rowClicked:))]
        fn row_clicked(&self, _: Option<&AnyObject>) {
            let p = self.parts();
            let Some(row) = self.row(p.table.clickedRow()) else {
                // Opening a session can reload the list before the mouse
                // button is released, and the table then forgets the row.
                p.window.makeFirstResponder(Some(&p.term));
                return;
            };
            match (&row.kind, row.session()) {
                (rows::Kind::Note { retry: true, .. }, _) => self.reach(&row.server),
                (rows::Kind::Add, _) => self.ask_for_session(&row.server),
                (rows::Kind::Found(n), _) => {
                    let port = if n.port == 22 { String::new() } else { n.port.to_string() };
                    self.ask_for_server([n.address(), n.name.clone(), port, String::new()]);
                }
                (_, Some(id)) => {
                    let failed = p.term.with_client(|c| matches!(c.view().status, Status::Failed(_)));
                    if failed == Some(true) {
                        self.open(&row.server, id);
                    }
                    p.window.makeFirstResponder(Some(&p.term));
                }
                _ => {}
            }
        }

        #[unsafe(method(newSession:))]
        fn new_session(&self, _: Option<&AnyObject>) {
            self.ask_for_session(&self.current().map_or(LOCAL.into(), |c| c.0));
        }
        #[unsafe(method(newSessionOnClicked:))]
        fn new_session_on_clicked(&self, _: Option<&AnyObject>) {
            if let Some(r) = self.clicked() {
                self.ask_for_session(&r.server);
            }
        }

        /// The + under a server's sessions.
        #[unsafe(method(newSessionButton:))]
        fn new_session_button(&self, sender: Option<&AnyObject>) {
            if let Some(r) = self.row_of(sender) {
                self.ask_for_session(&r.server);
            }
        }

        #[unsafe(method(renameSession:))]
        fn rename_session(&self, _: Option<&AnyObject>) {
            if let Some((server, id)) = self.current() {
                self.rename(&server, id);
            }
        }
        #[unsafe(method(renameClicked:))]
        fn rename_clicked(&self, _: Option<&AnyObject>) {
            if let Some((server, id)) = self.clicked().and_then(|r| Some((r.server.clone(), r.session()?))) {
                self.rename(&server, id);
            }
        }

        #[unsafe(method(endSession:))]
        fn end_session(&self, _: Option<&AnyObject>) {
            if let Some((server, id)) = self.current() {
                self.end(&server, id);
            }
        }
        #[unsafe(method(endClicked:))]
        fn end_clicked(&self, _: Option<&AnyObject>) {
            if let Some((server, id)) = self.clicked().and_then(|r| Some((r.server.clone(), r.session()?))) {
                self.end(&server, id);
            }
        }

        /// The ⓧ beside a session's name.
        #[unsafe(method(endButton:))]
        fn end_button(&self, sender: Option<&AnyObject>) {
            if let Some((server, id)) = self.row_of(sender).and_then(|r| Some((r.server.clone(), r.session()?))) {
                self.end(&server, id);
            }
        }

        #[unsafe(method(nextSession:))]
        fn next_session(&self, _: Option<&AnyObject>) {
            self.step(1);
        }
        #[unsafe(method(previousSession:))]
        fn previous_session(&self, _: Option<&AnyObject>) {
            self.step(-1);
        }

        #[unsafe(method(reconnect:))]
        fn reconnect(&self, _: Option<&AnyObject>) {
            self.ivars().managers.borrow().iter().for_each(|m| m.refresh());
            let failed = self.parts().term.with_client(|c| {
                c.wake();
                matches!(c.view().status, Status::Failed(_))
            });
            if let (Some(true), Some((server, id))) = (failed, self.current()) {
                self.open(&server, id);
            }
        }
        #[unsafe(method(reconnectClicked:))]
        fn reconnect_clicked(&self, _: Option<&AnyObject>) {
            if let Some(r) = self.clicked() {
                self.reach(&r.server);
            }
        }

        #[unsafe(method(addServer:))]
        fn add_server(&self, _: Option<&AnyObject>) {
            self.ask_for_server(Default::default());
        }

        #[unsafe(method(removeServer:))]
        fn remove_server(&self, _: Option<&AnyObject>) {
            let names: Vec<String> =
                self.ivars().managers.borrow().iter().map(|m| m.target.name().to_owned()).collect();
            let names: Vec<String> = names.into_iter().filter(|n| n != LOCAL).collect();
            let at = self.current().and_then(|c| names.iter().position(|n| *n == c.0)).unwrap_or(0);
            let field = Field { kind: Kind::Choice(names, at), ..Field::new("Server", "") };
            let message = "Its sessions keep running.";
            if let Some(v) = prompt(self.mtm(), "Remove a server", message, vec![field], "Remove") {
                self.remove(&v.concat());
            }
        }
        #[unsafe(method(removeClicked:))]
        fn remove_clicked(&self, _: Option<&AnyObject>) {
            if let Some(r) = self.clicked() {
                let title = format!("Remove {}?", r.server);
                if confirm(self.mtm(), &title, "Its sessions keep running.", "Remove") {
                    self.remove(&r.server);
                }
            }
        }

        #[unsafe(method(biggerText:))]
        fn bigger_text(&self, _: Option<&AnyObject>) {
            self.set_font_size(self.parts().term.font_size() + 1.0);
        }
        #[unsafe(method(smallerText:))]
        fn smaller_text(&self, _: Option<&AnyObject>) {
            self.set_font_size(self.parts().term.font_size() - 1.0);
        }
        #[unsafe(method(defaultText:))]
        fn default_text(&self, _: Option<&AnyObject>) {
            self.set_font_size(DEFAULT_FONT_SIZE);
        }

        #[unsafe(method(toggleOptionIsMeta:))]
        fn toggle_option_is_meta(&self, _: Option<&AnyObject>) {
            let term = &self.parts().term;
            term.set_option_is_meta(!term.option_is_meta());
            NSUserDefaults::standardUserDefaults().setBool_forKey(term.option_is_meta(), &ns(OPTION_IS_META));
        }
    }
);

fn toolbar_items() -> Retained<NSArray<NSToolbarItemIdentifier>> {
    // Adding a server sits over the sidebar; the rest act on sessions.
    let add_server = ns(BUTTONS[0].0);
    let session: Vec<_> = BUTTONS[1..].iter().map(|b| ns(b.0)).collect();
    // SAFETY: constants.
    unsafe {
        let mut items = vec![
            NSToolbarToggleSidebarItemIdentifier,
            NSToolbarFlexibleSpaceItemIdentifier,
            &*add_server,
            NSToolbarSidebarTrackingSeparatorItemIdentifier,
            NSToolbarFlexibleSpaceItemIdentifier,
        ];
        items.extend(session.iter().map(|i| &**i));
        NSArray::from_slice(&items)
    }
}

impl Controller {
    pub fn new(mtm: MainThreadMarker) -> Retained<Controller> {
        let this = Self::alloc(mtm).set_ivars(Ivars {
            rt: Runtime::new().expect("starting the network threads"),
            managers: RefCell::default(),
            browser: RefCell::default(),
            shown: RefCell::default(),
            parts: OnceCell::new(),
            current: RefCell::default(),
            last: RefCell::default(),
            clicked: RefCell::default(),
            reloading: Cell::default(),
            toast_until: Cell::default(),
            activity: RefCell::default(),
        });
        // SAFETY: the superclass's designated initialiser.
        unsafe { msg_send![super(this), init] }
    }

    fn parts(&self) -> &Parts {
        self.ivars().parts.get().expect("built at launch")
    }

    fn build(&self) {
        let mtm = self.mtm();
        menus::build(mtm);
        let defaults = NSUserDefaults::standardUserDefaults();
        let size = match defaults.doubleForKey(&ns(FONT_SIZE)) {
            0.0 => DEFAULT_FONT_SIZE,
            n => n,
        };
        let term = TermView::new(mtm, size, defaults.boolForKey(&ns(OPTION_IS_META)));
        // SAFETY: the menu's actions go to the view it is for.
        unsafe { term.setMenu(Some(&context_menu(mtm))) };

        let (table, side) = self.build_sidebar();
        let banner = NSTextField::wrappingLabelWithString(&ns(""), mtm);
        banner.setAlignment(NSTextAlignment::Center);
        banner.setTextColor(Some(&NSColor::blackColor()));
        banner.setDrawsBackground(true);
        banner.setHidden(true);
        let empty = NSTextField::wrappingLabelWithString(&ns(""), mtm);
        empty.setAlignment(NSTextAlignment::Center);
        empty.setTextColor(Some(&NSColor::secondaryLabelColor()));

        let right = NSView::new(mtm);
        for v in [&**term, &***banner, &***empty] {
            v.setTranslatesAutoresizingMaskIntoConstraints(false);
            right.addSubview(v);
        }
        // The content reaches under the toolbar; the terminal must not.
        let safe = right.safeAreaLayoutGuide();
        let c = [
            term.topAnchor().constraintEqualToAnchor(&safe.topAnchor()),
            term.bottomAnchor().constraintEqualToAnchor(&right.bottomAnchor()),
            term.leadingAnchor().constraintEqualToAnchor(&safe.leadingAnchor()),
            term.trailingAnchor().constraintEqualToAnchor(&right.trailingAnchor()),
            banner.topAnchor().constraintEqualToAnchor(&term.topAnchor()),
            banner.leadingAnchor().constraintEqualToAnchor(&term.leadingAnchor()),
            banner.trailingAnchor().constraintEqualToAnchor(&term.trailingAnchor()),
            empty.centerYAnchor().constraintEqualToAnchor(&term.centerYAnchor()),
            empty.leadingAnchor().constraintEqualToAnchor_constant(&term.leadingAnchor(), 40.0),
            empty.trailingAnchor().constraintEqualToAnchor_constant(&term.trailingAnchor(), -40.0),
        ];
        NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&c));

        let controller = |view: &NSView| {
            let c = NSViewController::new(mtm);
            c.setView(view);
            c
        };
        let split = NSSplitViewController::new(mtm);
        let left = NSSplitViewItem::sidebarWithViewController(&controller(&side));
        left.setMinimumThickness(180.0);
        left.setMaximumThickness(420.0);
        split.addSplitViewItem(&left);
        let main = NSSplitViewItem::splitViewItemWithViewController(&controller(&right));
        main.setMinimumThickness(320.0);
        split.addSplitViewItem(&main);

        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::Resizable
            | NSWindowStyleMask::FullSizeContentView;
        let frame = rect(0.0, 0.0, 1040.0, 680.0);
        // SAFETY: the window is kept in `parts`, so closing must not free it.
        let window = unsafe {
            let w = NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                frame,
                style,
                NSBackingStoreType::Buffered,
                false,
            );
            w.setReleasedWhenClosed(false);
            w
        };
        // The terminal's colours are dark whatever the system uses.
        // SAFETY: a constant.
        window.setAppearance(NSAppearance::appearanceNamed(unsafe { NSAppearanceNameDarkAqua }).as_deref());
        window.setTabbingMode(NSWindowTabbingMode::Disallowed);
        window.setContentViewController(Some(&split));
        window.setContentSize(frame.size);
        window.setMinSize(objc2_core_foundation::CGSize::new(560.0, 320.0));
        window.setTitle(&ns("Tether"));
        let toolbar = NSToolbar::initWithIdentifier(NSToolbar::alloc(mtm), &ns("main"));
        toolbar.setDelegate(Some(ProtocolObject::from_ref(self)));
        toolbar.setDisplayMode(NSToolbarDisplayMode::IconOnly);
        window.setToolbar(Some(&toolbar));
        window.setToolbarStyle(NSWindowToolbarStyle::Unified);
        window.center();
        window.setFrameAutosaveName(&ns("main"));
        let _ = self.ivars().parts.set(Parts { window, table, term, banner, empty });
        self.show_nothing("Choose a session at the left, or press ⌘N for a new one.");

        // SAFETY: the action takes the notification, and the controller lives
        // as long as the app.
        unsafe {
            NSWorkspace::sharedWorkspace().notificationCenter().addObserver_selector_name_object(
                self,
                sel!(didWake:),
                Some(NSWorkspaceDidWakeNotification),
                None,
            );
        }
        *self.ivars().activity.borrow_mut() =
            Some(NSProcessInfo::processInfo().beginActivityWithOptions_reason(
                NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
                &ns("Keeping sessions connected"),
            ));
        let me = Weak::from(self);
        timer(1.0, true, move |t| match me.load() {
            Some(me) => me.show_status(),
            None => t.invalidate(),
        });

        let window = &self.parts().window;
        window.setDelegate(Some(ProtocolObject::from_ref(self)));
        window.makeKeyAndOrderFront(None);
        NSApplication::sharedApplication(mtm).activate();

        *self.ivars().last.borrow_mut() = defaults.stringForKey(&ns(LAST_SESSION)).map(|s| s.to_string());
        self.start(Target::Local);
        match Config::load() {
            Ok(c) => {
                for s in c.servers {
                    self.start(Target::Ssh { program: c.ssh.clone(), server: s });
                }
            }
            Err(e) => tell("The list of servers could not be read", &format!("{e:#}")),
        }
        // Without a network there is nothing to find.
        *self.ivars().browser.borrow_mut() = Browser::start(list_changed()).ok();
        self.refresh_list();
    }

    fn button(
        &self,
        id: &NSToolbarItemIdentifier,
        label: &str,
        symbol: &str,
        action: &CStr,
    ) -> Retained<NSToolbarItem> {
        let i = NSToolbarItem::initWithItemIdentifier(NSToolbarItem::alloc(self.mtm()), id);
        i.setLabel(&ns(label));
        i.setToolTip(Some(&ns(label)));
        i.setBordered(true);
        let image =
            NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(symbol), Some(&ns(label)));
        i.setImage(image.as_deref());
        // SAFETY: every action in BUTTONS is defined on the controller and
        // takes its sender.
        unsafe {
            i.setTarget(Some(self));
            i.setAction(Some(Sel::register(action)));
        }
        i
    }

    /// Whether a menu item or toolbar button with this action can be used now.
    fn enabled(&self, action: Option<Sel>) -> bool {
        let is = |s| action == Some(s);
        // One question at a time.
        if NSApplication::sharedApplication(self.mtm()).modalWindow().is_some() {
            false
        } else if is(sel!(renameSession:)) || is(sel!(endSession:)) {
            self.current().is_some()
        } else if is(sel!(removeServer:)) {
            self.ivars().managers.borrow().len() > 1
        } else {
            true
        }
    }

    fn build_sidebar(&self) -> (Retained<NSTableView>, Retained<NSView>) {
        let mtm = self.mtm();
        let start = rect(0.0, 0.0, 230.0, 600.0);
        let table = NSTableView::initWithFrame(NSTableView::alloc(mtm), start);
        let column = NSTableColumn::initWithIdentifier(NSTableColumn::alloc(mtm), &ns("row"));
        column.setResizingMask(NSTableColumnResizingOptions::AutoresizingMask);
        table.addTableColumn(&column);
        // The one column is as wide as the sidebar, so a row's text can use it
        // all: see sidebarResized:.
        table
            .setColumnAutoresizingStyle(NSTableViewColumnAutoresizingStyle::FirstColumnOnlyAutoresizingStyle);
        table.setHeaderView(None);
        table.setStyle(NSTableViewStyle::SourceList);
        table.setAccessibilityLabel(Some(&ns("Sessions")));
        // Typing always goes to the terminal, also right after a click here.
        table.setRefusesFirstResponder(true);
        let menu = NSMenu::new(mtm);
        menu.setDelegate(Some(ProtocolObject::from_ref(self)));
        // SAFETY: the controller implements these protocols and the action, and
        // lives as long as the app.
        unsafe {
            table.setDataSource(Some(ProtocolObject::from_ref(self)));
            table.setDelegate(Some(ProtocolObject::from_ref(self)));
            table.setTarget(Some(self));
            table.setAction(Some(sel!(rowClicked:)));
            table.setMenu(Some(&menu));
        }
        let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), start);
        scroll.setDocumentView(Some(&table));
        scroll.setHasVerticalScroller(true);
        scroll.setDrawsBackground(false);
        let clip = scroll.contentView();
        clip.setPostsFrameChangedNotifications(true);
        // SAFETY: the action takes the notification, and the controller lives
        // as long as the app.
        unsafe {
            NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
                self,
                sel!(sidebarResized:),
                Some(NSViewFrameDidChangeNotification),
                Some(&clip),
            );
        }
        (table, scroll.into_super())
    }

    fn start(&self, target: Target) {
        let _guard = self.ivars().rt.enter();
        let m = Arc::new(Manager::start(target, list_changed()));
        self.ivars().managers.borrow_mut().push(m);
    }

    fn manager(&self, server: &str) -> Option<Arc<Manager>> {
        self.ivars().managers.borrow().iter().find(|m| m.target.name() == server).cloned()
    }

    fn row(&self, i: isize) -> Option<Row> {
        self.ivars().shown.borrow().get(usize::try_from(i).ok()?).cloned()
    }
    /// The row a button in the sidebar is in.
    fn row_of(&self, sender: Option<&AnyObject>) -> Option<Row> {
        let view = sender?.downcast_ref::<NSView>()?;
        self.row(self.parts().table.rowForView(view))
    }
    fn clicked(&self) -> Option<Row> {
        self.ivars().clicked.borrow().clone()
    }
    fn current(&self) -> Option<(String, SessionId)> {
        self.ivars().current.borrow().clone()
    }
    fn is_current(&self, server: &str, id: SessionId) -> bool {
        self.ivars().current.borrow().as_ref().is_some_and(|c| c.0 == server && c.1 == id)
    }

    /// Show the lists as the servers last sent them.
    pub fn refresh_list(&self) {
        let Some(p) = self.ivars().parts.get() else { return };
        let new: Vec<Row> = self
            .ivars()
            .managers
            .borrow()
            .iter()
            .flat_map(|m| rows::rows(m.target.name(), &m.view()))
            .chain(rows::found(self.found()))
            .collect();
        if *self.ivars().shown.borrow() != new {
            let badge = match rows::waiting(&new) {
                0 => None,
                n => Some(ns(&n.to_string())),
            };
            NSApplication::sharedApplication(self.mtm()).dockTile().setBadgeLabel(badge.as_deref());
            *self.ivars().shown.borrow_mut() = new;
            self.ivars().reloading.set(true);
            p.table.reloadData();
            self.ivars().reloading.set(false);
        }
        self.select_current();
        self.reopen_last();
    }

    /// Servers on the local network that could be added.
    fn found(&self) -> Vec<Nearby> {
        let managers = self.ivars().managers.borrow();
        let known = managers.iter().filter_map(|m| match &m.target {
            Target::Ssh { server, .. } => Some(server),
            Target::Local => None,
        });
        self.ivars().browser.borrow().as_ref().map_or_else(Vec::new, |b| b.new_ones(known))
    }

    fn reopen_last(&self) {
        let Some(last) = self.ivars().last.borrow().clone() else { return };
        let Some((server, name)) = last.split_once(':') else { return };
        let Some(m) = self.manager(server) else { return };
        if let Some(s) = m.view().sessions.iter().find(|s| s.name == name) {
            self.open_named(&m, s.id, s.name.clone());
        }
    }

    fn remember(&self, server: &str, name: &str) {
        let last = ns(&format!("{server}:{name}"));
        // SAFETY: a string is a property list value.
        unsafe { NSUserDefaults::standardUserDefaults().setObject_forKey(Some(&last), &ns(LAST_SESSION)) };
    }

    /// Mark the row of the session that is shown, if it is listed yet.
    fn select_current(&self) {
        let table = &self.parts().table;
        let row = self
            .ivars()
            .shown
            .borrow()
            .iter()
            .position(|r| r.session().is_some_and(|id| self.is_current(&r.server, id)));
        if table.selectedRow() == row.map_or(-1, |r| r as isize) {
            return;
        }
        self.ivars().reloading.set(true);
        match row {
            Some(r) => {
                table.selectRowIndexes_byExtendingSelection(&NSIndexSet::indexSetWithIndex(r), false);
                table.scrollRowToVisible(r as isize);
            }
            // SAFETY: the sender may be nil.
            None => unsafe { table.deselectAll(None) },
        }
        self.ivars().reloading.set(false);
    }

    fn step(&self, by: isize) {
        let current = self.current();
        let current = current.as_ref().map(|(s, id)| (s.as_str(), *id));
        let next = rows::neighbour(&self.ivars().shown.borrow(), current, by);
        let next = next.and_then(|i| self.row(i as isize));
        if let Some((server, id)) = next.and_then(|r| Some((r.server.clone(), r.session()?)))
            && !self.is_current(&server, id)
        {
            self.open(&server, id);
        }
    }

    /// Show a session at the right, leaving the one there now running.
    fn open(&self, server: &str, id: SessionId) {
        let Some(m) = self.manager(server) else { return };
        let name = m.view().sessions.iter().find(|s| s.id == id).map(|s| s.name.clone()).unwrap_or_default();
        self.open_named(&m, id, name);
    }

    fn open_named(&self, m: &Manager, id: SessionId, name: String) {
        let p = self.parts();
        let target = m.target.clone();
        let dial: Dial = Arc::new(move || {
            let target = target.clone();
            Box::pin(async move { target.connect().await })
        });
        let server = m.target.name().to_owned();
        p.window.setTitle(&ns(&clean(&name, 64)));
        p.window.setSubtitle(&ns(&server));
        self.ivars().last.take();
        self.remember(&server, &name);
        *self.ivars().current.borrow_mut() = Some((server, id));
        p.empty.setHidden(true);
        self.ivars().toast_until.set(None);
        let size = p.term.settle();
        let rt = self.ivars().rt.handle();
        p.term.set_client(Some(Client::start(rt, dial, id, name, size, info(), terminal_changed())));
        p.window.makeFirstResponder(Some(&p.term));
        self.select_current();
        self.show_status();
        m.refresh();
    }

    fn show_nothing(&self, why: &str) {
        let p = self.parts();
        *self.ivars().current.borrow_mut() = None;
        p.term.set_client(None);
        p.window.setTitle(&ns("Tether"));
        p.window.setSubtitle(&ns(""));
        p.banner.setHidden(true);
        p.empty.setStringValue(&ns(why));
        p.empty.setHidden(false);
        self.select_current();
    }

    /// Something changed in the session that is shown.
    pub fn refresh_terminal(&self) {
        let Some(p) = self.ivars().parts.get() else { return };
        p.term.refresh();
        let news = p.term.with_client(|c| {
            let mut v = c.view();
            let (clipboard, notice) = (v.clipboard.take(), v.notice.take());
            (clean(&v.name, 64), v.status.clone(), clipboard, notice, v.screen.take_attention())
        });
        let Some((name, status, clipboard, notice, attention)) = news else { return };
        if p.window.title().to_string() != name {
            p.window.setTitle(&ns(&name));
            if let Some((server, _)) = self.current() {
                self.remember(&server, &name);
            }
        }
        let app = NSApplication::sharedApplication(self.mtm());
        if attention && !app.isActive() {
            app.requestUserAttention(NSRequestUserAttentionType::InformationalRequest);
        }
        if let Some(text) = clipboard {
            copy(&text);
            self.toast("Copied");
        }
        if matches!(status, Status::Ended { before: false, .. }) {
            let server = self.current().map(|c| c.0);
            self.show_nothing(&format!("\"{name}\" ended."));
            if let Some(m) = server.and_then(|s| self.manager(&s)) {
                m.refresh();
            }
        } else {
            self.show_status();
        }
        if let Some(n) = notice {
            tell(&name, &n);
        }
    }

    fn show_status(&self) {
        let p = self.parts();
        let status = p.term.with_client(|c| {
            let v = c.view();
            (v.status.clone(), v.unsent)
        });
        let (Some((status, unsent)), Some((server, _))) = (status, self.current()) else { return };
        let text = match status {
            Status::Live => None,
            Status::Connecting => Some(format!("Connecting to {server}…")),
            // Short drops heal without a notice.
            Status::Lost { since, .. } if since.elapsed().as_millis() < 800 => None,
            Status::Lost { since, error } => {
                let queued = match unsent {
                    0 => String::new(),
                    n => format!(" {n} bytes typed will be sent."),
                };
                Some(format!("Reconnecting to {server} ({}s).{queued}\n{error}", since.elapsed().as_secs()))
            }
            Status::Ended { code, .. } => {
                Some(format!("This session has ended (exit code {code}). It is forgotten once you leave it."))
            }
            Status::Failed(e) => Some(format!("{e}\nPress ⌘R to try again.")),
        };
        match text {
            Some(t) => self.banner(&t, YELLOW),
            None if self.ivars().toast_until.get().is_some_and(|t| Instant::now() < t) => {}
            None => p.banner.setHidden(true),
        }
    }

    fn banner(&self, text: &str, back: Rgb) {
        let b = &self.parts().banner;
        b.setStringValue(&ns(text));
        b.setBackgroundColor(Some(&color(back)));
        b.setHidden(false);
    }

    fn toast(&self, text: &str) {
        self.banner(text, GREEN);
        self.ivars().toast_until.set(Some(Instant::now() + Duration::from_secs(1)));
        let me = Weak::from(self);
        timer(1.1, false, move |_| {
            if let Some(me) = me.load() {
                me.show_status();
            }
        });
    }

    fn set_font_size(&self, size: f64) {
        let term = &self.parts().term;
        term.set_font_size(size);
        NSUserDefaults::standardUserDefaults().setDouble_forKey(term.font_size(), &ns(FONT_SIZE));
    }

    /// Send a request and show what goes wrong.
    fn request(&self, server: &str, r: Request, then: impl FnOnce(&Controller, Reply) + 'static) {
        let Some(m) = self.manager(server) else { return };
        let me = Weak::from(self);
        let work = async move {
            let r = m.call(r).await;
            m.refresh();
            r
        };
        after(self.ivars().rt.handle(), self.mtm(), work, move |r| {
            let Some(me) = me.load() else { return };
            match r {
                Ok(r) => then(&me, r),
                Err(e) => tell("That did not work", &format!("{e:#}")),
            }
        });
    }

    fn ask_for_session(&self, server: &str) {
        let names: Vec<String> =
            self.ivars().managers.borrow().iter().map(|m| m.target.name().to_owned()).collect();
        let at = names.iter().position(|n| n == server).unwrap_or(0);
        let fields = vec![
            Field { kind: Kind::Choice(names, at), ..Field::new("Server", "") },
            Field::new("Run", "just a shell, or e.g. claude"),
            Field::new("Directory", "~"),
            Field::new("Name", "chosen from the command"),
        ];
        let Some(v) = prompt(self.mtm(), "New session", "", fields, "Start") else { return };
        let v: Vec<String> = v.iter().map(|s| s.trim().to_owned()).collect();
        let env = CLIENT_ENV.iter().filter_map(|k| Some((k.to_string(), std::env::var(k).ok()?)));
        let request = Request::Create(NewSession {
            command: v[1].clone(),
            cwd: v[2].clone(),
            name: v[3].clone(),
            env: env.collect(),
            size: self.parts().term.settle(),
            term: info(),
        });
        let server = v[0].clone();
        self.request(&server.clone(), request, move |me, r| {
            if let (Reply::Created(s), Some(m)) = (r, me.manager(&server)) {
                me.open_named(&m, s.id, s.name);
            }
        });
    }

    fn session_name(&self, server: &str, id: SessionId) -> Option<String> {
        self.manager(server)?.view().sessions.into_iter().find(|s| s.id == id).map(|s| s.name)
    }

    fn rename(&self, server: &str, id: SessionId) {
        let Some(name) = self.session_name(server, id) else { return };
        let field = Field { text: name, ..Field::new("", "Name") };
        if let Some(v) = prompt(self.mtm(), "Rename session", "", vec![field], "Rename") {
            self.request(server, Request::Rename { id, name: v.concat() }, |_, _| {});
        }
    }

    fn end(&self, server: &str, id: SessionId) {
        let Some(name) = self.session_name(server, id) else { return };
        let title = format!("End \"{}\"?", clean(&name, 64));
        if confirm(self.mtm(), &title, "Everything running in it stops.", "End") {
            self.request(server, Request::Kill { id }, |_, _| {});
        }
    }

    /// `typed` is what the fields hold at first.
    fn ask_for_server(&self, mut typed: [String; 4]) {
        let mut why = String::new();
        // Asks again, with the text kept, until it is right.
        let name = loop {
            let hints = [
                ("SSH to", "user@host, or an alias from ~/.ssh/config"),
                ("Name", "same as the host"),
                ("Port", "22, or from ~/.ssh/config"),
                ("Path", "of tether there, if not found"),
            ];
            let fields =
                hints.into_iter().zip(typed).map(|((l, h), text)| Field { text, ..Field::new(l, h) });
            let Some(v) = prompt(self.mtm(), "Add server", &why, fields.collect(), "Add") else { return };
            typed = v.try_into().unwrap_or_default();
            match self.save_server(&typed) {
                Ok(name) => break name,
                Err(e) => why = format!("{e:#}"),
            }
        };
        self.refresh_list();
        self.reach(&name);
    }

    fn save_server(&self, typed: &[String; 4]) -> Result<String> {
        let [ssh, name, port, path] = typed.each_ref().map(|s| s.trim());
        let port = match port {
            "" => None,
            p => match p.parse::<u16>() {
                Ok(p) if p > 0 => Some(p),
                _ => bail!("The port must be a number from 1 to 65535."),
            },
        };
        let mut server = Server::typed(name, ssh, port);
        server.remote_path = (!path.is_empty()).then(|| path.to_owned());
        // Read again, as the terminal client may have changed it meanwhile.
        let mut config = Config::load()?;
        let name = server.name.clone();
        config.add(server)?;
        self.start(Target::find(&config, &name)?);
        Ok(name)
    }

    fn remove(&self, name: &str) {
        if let Err(e) = Config::load().and_then(|mut c| c.remove(name)) {
            return tell("The server was not removed", &format!("{e:#}"));
        }
        self.ivars().managers.borrow_mut().retain(|m| m.target.name() != name);
        if self.current().is_some_and(|c| c.0 == name) {
            self.show_nothing("");
        }
        self.refresh_list();
    }

    /// Connect to a server, letting ssh ask questions if it does not go by itself.
    fn reach(&self, server: &str) {
        let Some(m) = self.manager(server) else { return };
        m.refresh();
        if server == LOCAL {
            return;
        }
        let name = server.to_owned();
        let work = async move {
            let r = reach(&m.target).await;
            m.refresh();
            r
        };
        after(self.ivars().rt.handle(), self.mtm(), work, move |r| {
            if let Err(e) = r {
                tell(&format!("{name} is not usable yet"), &format!("{e:#}"));
            }
        });
    }
}

async fn reach(target: &Target) -> Result<()> {
    if target.connect().await.is_ok() {
        return Ok(());
    }
    let me = std::env::current_exe().context("finding this app")?;
    check_with_askpass(target, &me).await?;
    if let Err(e) = target.connect().await {
        bail!(
            "Logging in worked, but connecting without questions did not: {e:#}\n\nTether reconnects by \
             itself, so it needs an SSH key it can use unattended. Set one up with ssh-copy-id, and load \
             it with ssh-add if it has a passphrase."
        );
    }
    Ok(())
}
