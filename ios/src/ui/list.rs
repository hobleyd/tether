//! The first screen: every server with its sessions.

use super::terminal::TerminalController;
use super::widgets::*;
use super::{after, app, list_changed};
use crate::hosts::{Host, Status};
use crate::keys::is_claude;
use crate::nearby::{Browser, Nearby};
use crate::servers::Server;
use crate::{ssh, term_info};
use anyhow::Result;
use block2::{DynBlock, RcBlock};
use objc2::rc::{Retained, Weak};
use objc2::runtime::Bool;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_foundation::{NSArray, NSIndexPath, NSInteger, NSObjectProtocol};
use objc2_ui_kit::*;
use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use tether_core::proto::{NewSession, Reply, Request, SessionInfo};
use tether_core::screen::{Size, clean};

/// A row as shown, so the table is only reloaded when something visible changed.
#[derive(Clone, PartialEq)]
struct Row {
    title: String,
    detail: String,
    tint: Option<(u8, u8, u8)>,
    unread: bool,
    kind: RowKind,
}

#[derive(Clone, PartialEq)]
enum RowKind {
    Session(u64),
    New,
    Status(Status),
    /// On the local network, and not added yet.
    Found(Nearby),
}

#[derive(Clone, PartialEq)]
struct Section {
    /// Empty for the servers found on the local network.
    server: String,
    rows: Vec<Row>,
}

#[derive(Default)]
pub struct Ivars {
    hosts: RefCell<Vec<Host>>,
    shown: RefCell<Vec<Section>>,
    visible: Cell<bool>,
    /// While the list can be seen.
    browser: RefCell<Option<Browser>>,
}

define_class!(
    #[unsafe(super(UITableViewController))]
    #[thread_kind = MainThreadOnly]
    #[name = "TetherListController"]
    #[ivars = Ivars]
    pub struct ListController;

    unsafe impl NSObjectProtocol for ListController {}

    impl ListController {
        #[unsafe(method(viewDidLoad))]
        fn view_did_load(&self) {
            let _: () = unsafe { msg_send![super(self), viewDidLoad] };
            let mtm = self.mtm();
            self.setTitle(Some(&ns("Tether")));
            let me = Weak::from(self);
            let add = action(mtm, "Add server", "plus", move || {
                if let Some(me) = me.load() {
                    me.add_server();
                }
            });
            let item = UIBarButtonItem::initWithPrimaryAction(UIBarButtonItem::alloc(mtm), Some(&add));
            self.navigationItem().setRightBarButtonItem(Some(&item));
            let servers = app().store.borrow().servers.clone();
            for s in servers {
                self.start(s);
            }
            self.refresh();
        }

        #[unsafe(method(viewWillAppear:))]
        fn view_will_appear(&self, animated: bool) {
            let _: () = unsafe { msg_send![super(self), viewWillAppear: animated] };
            self.ivars().visible.set(true);
            self.set_active(true);
        }

        #[unsafe(method(viewDidAppear:))]
        fn view_did_appear(&self, animated: bool) {
            let _: () = unsafe { msg_send![super(self), viewDidAppear: animated] };
            if let Some(t) = app().trouble.take() {
                tell(self, "Something went wrong", &t);
            }
        }

        #[unsafe(method(viewDidDisappear:))]
        fn view_did_disappear(&self, animated: bool) {
            let _: () = unsafe { msg_send![super(self), viewDidDisappear: animated] };
            self.ivars().visible.set(false);
            self.set_active(false);
        }
    }

    unsafe impl UITableViewDataSource for ListController {
        #[unsafe(method(numberOfSectionsInTableView:))]
        fn sections(&self, _: &UITableView) -> NSInteger {
            self.ivars().shown.borrow().len() as NSInteger
        }

        #[unsafe(method(tableView:numberOfRowsInSection:))]
        fn rows(&self, _: &UITableView, section: NSInteger) -> NSInteger {
            self.ivars().shown.borrow().get(section as usize).map_or(0, |s| s.rows.len()) as NSInteger
        }

        #[unsafe(method_id(tableView:cellForRowAtIndexPath:))]
        fn cell(&self, table: &UITableView, at: &NSIndexPath) -> Retained<UITableViewCell> {
            self.make_cell(table, at)
        }
    }

    unsafe impl UIScrollViewDelegate for ListController {}

    unsafe impl UITableViewDelegate for ListController {
        #[unsafe(method_id(tableView:viewForHeaderInSection:))]
        fn header(&self, _: &UITableView, section: NSInteger) -> Option<Retained<UIView>> {
            self.make_header(section as usize)
        }

        #[unsafe(method(tableView:heightForHeaderInSection:))]
        fn header_height(&self, _: &UITableView, _: NSInteger) -> f64 {
            44.0
        }

        #[unsafe(method(tableView:didSelectRowAtIndexPath:))]
        fn selected(&self, table: &UITableView, at: &NSIndexPath) {
            table.deselectRowAtIndexPath_animated(at, true);
            let Some((server, row)) = self.row(at) else { return };
            match row.kind {
                RowKind::Session(id) => {
                    if let Some(s) = self.session(&server, id) {
                        self.open(&server, &s);
                    }
                }
                RowKind::New => self.new_session(&server),
                RowKind::Found(n) => {
                    let port = if n.port == 22 { String::new() } else { format!(":{}", n.port) };
                    self.ask_for_server([n.address() + &port, n.name, String::new()], "");
                }
                RowKind::Status(Status::Untrusted { key, fingerprint }) => self.trust(&server, key, &fingerprint),
                RowKind::Status(Status::Refused) => self.set_up_key(&server),
                RowKind::Status(_) => self.with_host(&server, |h| h.refresh()),
            }
        }

        #[unsafe(method_id(tableView:trailingSwipeActionsConfigurationForRowAtIndexPath:))]
        fn swipe(&self, _: &UITableView, at: &NSIndexPath) -> Option<Retained<UISwipeActionsConfiguration>> {
            self.make_swipe(at)
        }
    }
);

impl ListController {
    pub fn new(mtm: MainThreadMarker) -> Retained<ListController> {
        let this = Self::alloc(mtm).set_ivars(Ivars::default());
        // SAFETY: the superclass's designated initialiser.
        unsafe { msg_send![super(this), initWithStyle: UITableViewStyle::InsetGrouped] }
    }

    fn start(&self, server: Server) {
        let host = Host::start(
            app().rt.handle(),
            server,
            app().key.clone(),
            self.ivars().visible.get(),
            list_changed(),
        );
        let mut hosts = self.ivars().hosts.borrow_mut();
        match hosts.iter_mut().find(|h| h.server.name == host.server.name) {
            Some(h) => *h = host,
            None => hosts.push(host),
        }
    }

    fn make_cell(&self, table: &UITableView, at: &NSIndexPath) -> Retained<UITableViewCell> {
        let id = ns("row");
        let cell = table.dequeueReusableCellWithIdentifier(&id).unwrap_or_else(|| {
            let cell = UITableViewCell::alloc(self.mtm());
            UITableViewCell::initWithStyle_reuseIdentifier(cell, UITableViewCellStyle::Subtitle, Some(&id))
        });
        let Some((_, row)) = self.row(at) else { return cell };
        #[allow(deprecated)]
        if let (Some(title), Some(detail)) = (cell.textLabel(), cell.detailTextLabel()) {
            title.setText(Some(&ns(&row.title)));
            // Always set, as cells are reused.
            let size = UIFont::labelFontSize();
            let font = if row.unread { bold_italic(size) } else { UIFont::systemFontOfSize(size) };
            // SAFETY: a plain property, given a font.
            unsafe { title.setFont(Some(&font)) };
            text_color(&title, &row.tint.map_or_else(UIColor::labelColor, color));
            detail.setText(Some(&ns(&row.detail)));
            text_color(&detail, &UIColor::secondaryLabelColor());
            detail.setNumberOfLines(if matches!(row.kind, RowKind::Status(_)) { 0 } else { 1 });
        }
        cell.setAccessoryType(match row.kind {
            RowKind::Session(_) => UITableViewCellAccessoryType::DisclosureIndicator,
            _ => UITableViewCellAccessoryType::None,
        });
        cell
    }

    fn make_header(&self, section: usize) -> Option<Retained<UIView>> {
        let name = self.ivars().shown.borrow().get(section)?.server.clone();
        let mtm = self.mtm();
        if name.is_empty() {
            let l = UILabel::new(mtm);
            l.setText(Some(&ns("On this network")));
            text_color(&l, &UIColor::secondaryLabelColor());
            return Some(l.into_super());
        }
        let b = UIButton::buttonWithType(UIButtonType::System, mtm);
        b.setTitle_forState(Some(&ns(&format!("{name}  ⋯"))), UIControlState::Normal);
        b.setContentHorizontalAlignment(UIControlContentHorizontalAlignment::Leading);
        b.setAccessibilityLabel(Some(&ns(&format!("{name}, server options"))), mtm);
        let on = |title, icon, f: fn(&ListController, &str)| {
            let (me, name) = (Weak::from(self), name.clone());
            action(mtm, title, icon, move || {
                if let Some(me) = me.load() {
                    f(&me, &name);
                }
            })
        };
        b.setMenu(Some(&menu(
            mtm,
            vec![
                on("New session", "plus.rectangle", ListController::new_session),
                on("Set up SSH key", "key", ListController::set_up_key),
                on("Reconnect", "arrow.clockwise", |me, name| me.with_host(name, |h| h.refresh())),
                destructive(on("Remove server", "trash", ListController::remove_server)),
            ],
        )));
        b.setShowsMenuAsPrimaryAction(true);
        Some(b.into_super().into_super())
    }

    fn make_swipe(&self, at: &NSIndexPath) -> Option<Retained<UISwipeActionsConfiguration>> {
        let (server, row) = self.row(at)?;
        let RowKind::Session(id) = row.kind else { return None };
        let mtm = self.mtm();
        let make = |title: &str, style, f: fn(&ListController, &str, u64)| {
            let (me, server) = (Weak::from(self), server.clone());
            type Done = NonNull<DynBlock<dyn Fn(Bool)>>;
            let block =
                RcBlock::new(move |_: NonNull<UIContextualAction>, _: NonNull<UIView>, done: Done| {
                    if let Some(me) = me.load() {
                        f(&me, &server, id);
                    }
                    // False: the row stays until the server confirms.
                    // SAFETY: UIKit passes a valid block.
                    unsafe { done.as_ref() }.call((Bool::NO,));
                });
            // SAFETY: UIKit copies the block and calls it on the main thread.
            unsafe {
                UIContextualAction::contextualActionWithStyle_title_handler(
                    style,
                    Some(&ns(title)),
                    RcBlock::as_ptr(&block),
                    mtm,
                )
            }
        };
        let end = make("End", UIContextualActionStyle::Destructive, ListController::end_session);
        let rename = make("Rename", UIContextualActionStyle::Normal, ListController::rename_session);
        let c = UISwipeActionsConfiguration::configurationWithActions(
            &NSArray::from_retained_slice(&[end, rename]),
            mtm,
        );
        // A full swipe is too easy to do by accident.
        c.setPerformsFirstActionWithFullSwipe(false);
        Some(c)
    }

    pub fn set_active(&self, on: bool) {
        let on = on && self.ivars().visible.get();
        self.ivars().hosts.borrow().iter().for_each(|h| h.set_active(on));
        let mut browser = self.ivars().browser.borrow_mut();
        if browser.is_some() != on {
            *browser = on.then(|| Browser::start(list_changed()));
        }
    }

    fn with_host(&self, name: &str, f: impl FnOnce(&Host)) {
        if let Some(h) = self.ivars().hosts.borrow().iter().find(|h| h.server.name == name) {
            f(h);
        }
    }

    fn session(&self, server: &str, id: u64) -> Option<SessionInfo> {
        let mut found = None;
        self.with_host(server, |h| found = h.view().sessions.into_iter().find(|s| s.id == id));
        found
    }

    fn row(&self, at: &NSIndexPath) -> Option<(String, Row)> {
        let shown = self.ivars().shown.borrow();
        let s = shown.get(at.section() as usize)?;
        Some((s.server.clone(), s.rows.get(at.row() as usize)?.clone()))
    }

    /// Servers on the local network that could be added.
    fn found(&self) -> Option<Section> {
        let mut all = self.ivars().browser.borrow().as_ref()?.all();
        let hosts = self.ivars().hosts.borrow();
        all.retain(|n| !hosts.iter().any(|h| h.server.host.eq_ignore_ascii_case(&n.host)));
        let row = |n: Nearby| Row {
            title: n.name.clone(),
            detail: format!("Tap to add, as {}", n.user),
            tint: Some((0x6c, 0xae, 0xf5)),
            unread: false,
            kind: RowKind::Found(n),
        };
        (!all.is_empty()).then(|| Section { server: String::new(), rows: all.into_iter().map(row).collect() })
    }

    pub fn refresh(&self) {
        let mut new: Vec<Section> = self.ivars().hosts.borrow().iter().map(section).collect();
        new.extend(self.found());
        if *self.ivars().shown.borrow() == new && !new.is_empty() {
            return;
        }
        let empty = new.is_empty();
        *self.ivars().shown.borrow_mut() = new;
        let Some(table) = self.tableView() else { return };
        table.reloadData();
        let hint = empty.then(|| {
            let l = UILabel::new(self.mtm());
            l.setText(Some(&ns(
                "Tap + to add a server that has tether installed. Those on this network appear here by \
                 themselves after “tether broadcast on” is run there.",
            )));
            l.setTextAlignment(objc2_ui_kit::NSTextAlignment::Center);
            text_color(&l, &UIColor::secondaryLabelColor());
            l.setNumberOfLines(0);
            l
        });
        table.setBackgroundView(hint.as_deref().map(|l| &**l));
    }

    fn open(&self, server: &str, s: &SessionInfo) {
        let mut known = None;
        self.with_host(server, |h| known = Some(h.server.clone()));
        let (Some(server), Some(nav)) = (known, self.navigationController()) else { return };
        let t = TerminalController::new(
            self.mtm(),
            server,
            s.id,
            s.name.clone(),
            is_claude(&s.command, &s.title),
        );
        nav.pushViewController_animated(&t, true);
    }

    fn save(&self, server: Server) -> bool {
        if let Err(e) = app().store.borrow_mut().put(server.clone()) {
            tell(self, "Could not save", &format!("{e:#}"));
            return false;
        }
        self.start(server);
        self.refresh();
        true
    }

    fn add_server(&self) {
        self.ask_for_server([String::new(), String::new(), String::new()], "");
    }

    /// `why` says what came of the last try, whose text is kept.
    fn ask_for_server(&self, typed: [String; 3], why: &str) {
        let hints = [
            ("user@host or user@host:port", Kind::Address),
            ("Name (optional)", Kind::Literal),
            ("Path of tether there (optional)", Kind::Literal),
        ];
        let fields = hints.into_iter().zip(typed).map(|((hint, kind), text)| Field { hint, text, kind });
        let me = Weak::from(self);
        let add = move |t: Vec<String>| {
            let Some(me) = me.load() else { return };
            let typed: [String; 3] = t.try_into().unwrap_or_default();
            match Server::parse(&typed[1], &typed[0], &typed[2]) {
                Ok(s) if app().store.borrow().servers.iter().any(|o| o.name == s.name) => {
                    me.ask_for_server(typed, &format!("There is already a server named \"{}\".", s.name));
                }
                Ok(s) => {
                    me.save(s);
                }
                Err(e) => me.ask_for_server(typed, &format!("{e:#}")),
            }
        };
        let me = Weak::from(self);
        // Any button closes the prompt, so show it again to carry on.
        let copy = move |t: Vec<String>| {
            let Some(me) = me.load() else { return };
            copy_key();
            me.ask_for_server(
                t.try_into().unwrap_or_default(),
                "Key copied. Add it as a line of ~/.ssh/authorized_keys on the server.",
            );
        };
        prompt_or(
            self,
            "Add server",
            why,
            fields.collect(),
            vec![("Add", Box::new(add)), ("Copy this iPhone's SSH key", Box::new(copy))],
        );
    }

    fn remove_server(&self, name: &str) {
        let (me, server) = (Weak::from(self), name.to_owned());
        confirm(self, &format!("Remove {name}?"), "Its sessions keep running.", "Remove", move || {
            let Some(me) = me.load() else { return };
            if let Err(e) = app().store.borrow_mut().remove(&server) {
                tell(&me, "Could not save", &format!("{e:#}"));
                return;
            }
            me.ivars().hosts.borrow_mut().retain(|h| h.server.name != server);
            me.refresh();
        });
    }

    fn trust(&self, name: &str, key: String, fingerprint: &str) {
        let (me, name2) = (Weak::from(self), name.to_owned());
        let accept = move || {
            let Some(me) = me.load() else { return };
            let mut server = None;
            me.with_host(&name2, |h| server = Some(h.server.clone()));
            if let Some(mut s) = server {
                s.host_key = Some(key.clone());
                me.save(s);
            }
        };
        choose(
            self,
            &format!("Trust {name}?"),
            &format!(
                "This is the first connection. Its host key is\n\n{fingerprint}\n\nTo check it, run \
                 ssh-keygen -lf on the matching .pub file in /etc/ssh there."
            ),
            vec![("Trust", UIAlertActionStyle::Default, Box::new(accept))],
        );
    }

    /// Get this phone's key into the server's `authorized_keys`.
    fn set_up_key(&self, name: &str) {
        let mut server = None;
        self.with_host(name, |h| server = Some(h.server.clone()));
        let Some(server) = server else { return };
        let me = Weak::from(self);
        let by_password = move || {
            let (Some(this), server) = (me.load(), server.clone()) else { return };
            let title = format!("Password for {}@{}", server.user, server.host);
            let me = me.clone();
            let field = Field::new("Password", Kind::Password);
            prompt(
                &this,
                &title,
                "Used once to add the key, and not saved.",
                vec![field],
                "Add key",
                move |t| {
                    let Some(this) = me.load() else { return };
                    let (server, key, password) = (server.clone(), app().key.clone(), t.concat());
                    let work =
                        async move { ssh::install_key(&server, &key, &password).await.map(|_| server.name) };
                    let me = me.clone();
                    after(this.mtm(), work, move |r: Result<String>| {
                        let Some(me) = me.load() else { return };
                        match r {
                            Ok(name) => me.with_host(&name, |h| h.refresh()),
                            Err(e) => tell(&me, "The key was not added", &format!("{e:#}")),
                        }
                    });
                },
            );
        };
        let shown = key_line();
        choose(
            self,
            "Set up SSH key",
            &format!("{name} must list this iPhone's key in ~/.ssh/authorized_keys:\n\n{shown}"),
            vec![
                ("Add it with a password", UIAlertActionStyle::Default, Box::new(by_password)),
                ("Copy the key", UIAlertActionStyle::Default, Box::new(copy_key)),
            ],
        );
    }

    fn new_session(&self, name: &str) {
        let fields = vec![
            Field::new("Command, e.g. claude (optional)", Kind::Literal),
            Field::new("Directory, e.g. ~/src/api (optional)", Kind::Literal),
            Field::new("Name (optional)", Kind::Literal),
        ];
        let (me, server) = (Weak::from(self), name.to_owned());
        prompt(self, &format!("New session on {name}"), "", fields, "Start", move |t| {
            let Some(this) = me.load() else { return };
            let [command, cwd, name]: [String; 3] = t.try_into().unwrap_or_default();
            let request = Request::Create(NewSession {
                name,
                cwd,
                command,
                env: vec![
                    ("COLORTERM".into(), "truecolor".into()),
                    ("TERM_PROGRAM".into(), "tether-ios".into()),
                ],
                // The real size follows on attaching.
                size: Size { cols: 54, rows: 30 },
                term: term_info(),
            });
            let (me, server2) = (me.clone(), server.clone());
            this.request(&server, request, move |r| {
                if let (Some(me), Reply::Created(s)) = (me.load(), r) {
                    me.open(&server2, &s);
                }
            });
        });
    }

    fn end_session(&self, server: &str, id: u64) {
        let Some(s) = self.session(server, id) else { return };
        let (me, server) = (Weak::from(self), server.to_owned());
        let title = format!("End {}?", clean(&s.name, 64));
        confirm(self, &title, "Everything running in it stops.", "End", move || {
            if let Some(me) = me.load() {
                me.request(&server, Request::Kill { id }, |_| {});
            }
        });
    }

    fn rename_session(&self, server: &str, id: u64) {
        let Some(s) = self.session(server, id) else { return };
        let (me, server) = (Weak::from(self), server.to_owned());
        let field = Field { text: s.name, ..Field::new("Name", Kind::Literal) };
        prompt(self, "Rename session", "", vec![field], "Rename", move |t| {
            if let Some(me) = me.load() {
                me.request(&server, Request::Rename { id, name: t.concat() }, |_| {});
            }
        });
    }

    fn request(&self, server: &str, r: Request, then: impl FnOnce(Reply) + 'static) {
        let me = Weak::from(self);
        let name = server.to_owned();
        self.with_host(server, |h| {
            after(self.mtm(), h.call(r), move |r| {
                let Some(me) = me.load() else { return };
                match r {
                    Ok(r) => {
                        me.with_host(&name, |h| h.refresh());
                        then(r);
                    }
                    Err(e) => tell(&me, "That did not work", &format!("{e:#}")),
                }
            });
        });
    }
}

/// This iPhone's line for `authorized_keys`.
fn key_line() -> String {
    ssh::public_line(&app().key).unwrap_or_default()
}

fn copy_key() {
    super::term::copy(&key_line());
}

/// For names of sessions with something new to see.
fn bold_italic(size: f64) -> Retained<UIFont> {
    let bold = UIFont::boldSystemFontOfSize(size);
    let traits = UIFontDescriptorSymbolicTraits::TraitBold | UIFontDescriptorSymbolicTraits::TraitItalic;
    // SAFETY: only used on the main thread, like all of this.
    let both = unsafe { bold.fontDescriptor() }.fontDescriptorWithSymbolicTraits(traits);
    both.map_or(bold, |d| UIFont::fontWithDescriptor_size(&d, size))
}

fn section(h: &Host) -> Section {
    const AMBER: (u8, u8, u8) = (0xf0, 0xb4, 0x40);
    let v = h.view();
    let mut rows = vec![];
    let mut status = |title: &str, detail: String, tint| {
        rows.push(Row {
            title: title.into(),
            detail,
            tint,
            unread: false,
            kind: RowKind::Status(v.status.clone()),
        });
    };
    match &v.status {
        Status::Online => {}
        Status::Connecting => status("Connecting…", String::new(), None),
        Status::Offline(e) => status("Not connected", format!("{e}\nTap to try again."), Some(AMBER)),
        Status::Untrusted { .. } => status("New server", "Tap to check its host key.".into(), Some(AMBER)),
        Status::Refused => {
            status("SSH key not accepted yet", "Tap to add this iPhone's key.".into(), Some(AMBER));
        }
    }
    for s in &v.sessions {
        let what = clean(if s.title.is_empty() { &s.command } else { &s.title }, 100);
        let state = match s.exited {
            Some(c) => format!("ended ({c})"),
            None if s.attached > 0 => "attached".into(),
            None => ago(s.idle_secs),
        };
        rows.push(Row {
            title: format!("{}{}", if s.attention { "◆ " } else { "" }, clean(&s.name, 64)),
            detail: if what.is_empty() { state } else { format!("{state} · {what}") },
            tint: s.attention.then_some(AMBER),
            unread: s.unread,
            kind: RowKind::Session(s.id),
        });
    }
    if v.status == Status::Online {
        rows.push(Row {
            title: "New session".into(),
            detail: String::new(),
            tint: Some((0x6c, 0xae, 0xf5)),
            unread: false,
            kind: RowKind::New,
        });
    }
    Section { server: h.server.name.clone(), rows }
}

fn ago(secs: u64) -> String {
    match secs {
        0..10 => "active".into(),
        10..60 => "under a minute ago".into(),
        60..3600 => format!("{} min ago", secs / 60),
        3600..86400 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86400),
    }
}
