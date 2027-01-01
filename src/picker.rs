//! The entry screen: every server with its sessions.

use crate::config::{LOCAL, Server};
use crate::manager::{Manager, Status, View};
use crate::nearby::{Browser, Nearby};
use crate::proto::*;
use crate::screen::{TermInfo, clean};
use crate::term;
use crate::transport::Target;
use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Padding, Paragraph};
use std::io::stdout;
use std::time::{Duration, Instant};
use tether::CLIENT_ENV;
use unicode_width::UnicodeWidthStr;

pub enum Action {
    Attach { server: usize, id: SessionId, name: String },
    AddServer(Server),
    RemoveServer(String),
    Quit,
}

#[derive(Clone, PartialEq)]
struct Key {
    server: String,
    session: Option<SessionId>,
}

struct Field {
    label: &'static str,
    hint: &'static str,
    value: String,
}

enum Purpose {
    NewSession(usize),
    Rename(usize, SessionId),
    AddServer,
}

enum Dialog {
    None,
    Form { title: String, purpose: Purpose, fields: Vec<Field>, focus: usize },
    Confirm { text: String, server: usize, id: Option<SessionId> },
}

pub struct Picker {
    selected: Option<Key>,
    dialog: Dialog,
    pub notice: Option<(String, Instant)>,
    list: ListState,
    browser: Option<Browser>,
    /// Servers on the local network that are not in the list.
    nearby: Vec<Nearby>,
    /// Which of them the form was last filled in with.
    filled: Option<Nearby>,
}

struct Row {
    server: usize,
    session: Option<SessionInfo>,
}

pub fn new_session(name: String, cwd: String, command: String, info: &TermInfo) -> NewSession {
    let env = CLIENT_ENV.iter().filter_map(|k| Some((k.to_string(), std::env::var(k).ok()?)));
    NewSession { name, cwd, command, env: env.collect(), size: term::current_size(), term: info.clone() }
}

fn wait<T>(f: impl Future<Output = T>) -> T {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(f))
}

impl Picker {
    pub fn new(browser: Option<Browser>) -> Picker {
        Picker {
            selected: None,
            dialog: Dialog::None,
            notice: None,
            list: ListState::default(),
            browser,
            nearby: vec![],
            filled: None,
        }
    }

    pub fn say(&mut self, text: impl Into<String>) {
        self.notice = Some((clean(&text.into(), 300), Instant::now()));
    }

    pub fn select_server(&mut self, name: &str) {
        self.selected = Some(Key { server: name.to_owned(), session: None });
    }

    pub fn select_session(&mut self, server: &str, id: SessionId) {
        self.selected = Some(Key { server: server.to_owned(), session: Some(id) });
    }

    /// Show the list until the user picks something that needs the terminal.
    pub fn run(&mut self, managers: &[Manager], info: &TermInfo) -> Result<Action> {
        // Not `Terminal::clear`, which fails on terminals slow to report the cursor.
        execute!(stdout(), EnterAlternateScreen, terminal::Clear(terminal::ClearType::All))?;
        let r = self.event_loop(managers, info);
        execute!(stdout(), LeaveAlternateScreen, ratatui::crossterm::cursor::Show)?;
        r
    }

    fn event_loop(&mut self, managers: &[Manager], info: &TermInfo) -> Result<Action> {
        let mut terminal = ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(stdout()))?;
        loop {
            let views: Vec<View> = managers.iter().map(Manager::view).collect();
            let rows = rows(&views);
            let index = self.locate(&rows, managers);
            if let Some(b) = &self.browser {
                self.nearby = b.new_ones(managers.iter().filter_map(|m| match &m.target {
                    Target::Ssh { server, .. } => Some(server),
                    Target::Local => None,
                }));
            }
            if self.notice.as_ref().is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(8)) {
                self.notice = None;
            }
            terminal.draw(|f| self.draw(f, managers, &views, &rows, index))?;
            if !event::poll(Duration::from_millis(200))? {
                continue;
            }
            let (code, mods) = match event::read()? {
                Event::Key(k) if k.kind != KeyEventKind::Release => (k.code, k.modifiers),
                Event::Paste(t) => {
                    if let Dialog::Form { fields, focus, .. } = &mut self.dialog {
                        fields[*focus].value.push_str(&clean(&t, 500));
                    }
                    continue;
                }
                _ => continue,
            };
            let ctrl = mods.contains(KeyModifiers::CONTROL);
            if ctrl && code == KeyCode::Char('c') {
                match self.dialog {
                    Dialog::None => return Ok(Action::Quit),
                    _ => self.dialog = Dialog::None,
                }
                continue;
            }
            let action = match self.dialog {
                Dialog::None => self.list_key(code, managers, &views, &rows, index),
                Dialog::Form { .. } => self.form_key(code, ctrl, managers, info),
                Dialog::Confirm { .. } => self.confirm_key(code, managers),
            };
            if let Some(a) = action {
                return Ok(a);
            }
        }
    }

    /// Row of the current selection, falling back to something sensible.
    fn locate(&mut self, rows: &[Row], managers: &[Manager]) -> usize {
        let key = |r: &Row| Key {
            server: managers[r.server].target.name().to_owned(),
            session: r.session.as_ref().map(|s| s.id),
        };
        let found = match &self.selected {
            Some(sel) => rows.iter().position(|r| key(r) == *sel),
            // At startup, prefer the first session that appears.
            None => return rows.iter().position(|r| r.session.is_some()).unwrap_or(0),
        };
        found.unwrap_or_else(|| {
            let i = self.list.selected().unwrap_or(0).min(rows.len() - 1);
            // A new session may not be listed yet; keep waiting for it.
            let waiting = self.selected.as_ref().is_some_and(|s| s.session.is_some());
            if !waiting {
                self.selected = Some(key(&rows[i]));
            }
            i
        })
    }

    fn list_key(
        &mut self,
        code: KeyCode,
        managers: &[Manager],
        views: &[View],
        rows: &[Row],
        index: usize,
    ) -> Option<Action> {
        let row = &rows[index];
        let server = row.server;
        let online = views[server].status == Status::Online;
        let server_name = managers[server].target.name();
        let go = |i: usize| {
            let r = &rows[i.min(rows.len() - 1)];
            Some(Key {
                server: managers[r.server].target.name().to_owned(),
                session: r.session.as_ref().map(|s| s.id),
            })
        };
        match code {
            KeyCode::Char('q') | KeyCode::Esc => return Some(Action::Quit),
            KeyCode::Up | KeyCode::Char('k') => self.selected = go(index.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => self.selected = go(index + 1),
            KeyCode::Home | KeyCode::Char('g') => self.selected = go(0),
            KeyCode::End | KeyCode::Char('G') => self.selected = go(rows.len()),
            KeyCode::Char('R') => managers.iter().for_each(Manager::refresh),
            KeyCode::Char('a') => {
                self.filled = None;
                self.dialog = Dialog::Form {
                    title: "Add server".into(),
                    purpose: Purpose::AddServer,
                    focus: 0,
                    fields: vec![
                        field("SSH to", "user@host, or an alias from ~/.ssh/config", ""),
                        field("Name", "same as the host", ""),
                        field("Port", "22, or from ~/.ssh/config", ""),
                    ],
                }
            }
            KeyCode::Char('D') if row.session.is_none() => {
                if server_name == LOCAL {
                    self.say("this machine is always listed");
                } else {
                    self.dialog = Dialog::Confirm {
                        text: format!("Remove {server_name} from the list? Its sessions keep running."),
                        server,
                        id: None,
                    };
                }
            }
            _ if !online && !matches!(code, KeyCode::Enter | KeyCode::Char('n' | 'r' | 'x')) => {}
            _ if !online => {
                managers[server].refresh();
                self.say(format!("{server_name} is not connected yet, retrying"));
            }
            KeyCode::Char('n') => self.new_form(server, server_name),
            KeyCode::Enter => match &row.session {
                Some(s) => {
                    return Some(Action::Attach { server, id: s.id, name: s.name.clone() });
                }
                None => self.new_form(server, server_name),
            },
            KeyCode::Char('r') => {
                if let Some(s) = &row.session {
                    self.dialog = Dialog::Form {
                        title: "Rename session".into(),
                        purpose: Purpose::Rename(server, s.id),
                        fields: vec![field("Name", "", &s.name)],
                        focus: 0,
                    }
                }
            }
            KeyCode::Char('x') => {
                if let Some(s) = &row.session {
                    let name = clean(&s.name, 64);
                    let text = match s.exited {
                        Some(_) => format!("Discard \"{name}\" and its output?"),
                        None => format!("Kill \"{name}\" and everything running in it?"),
                    };
                    self.dialog = Dialog::Confirm { text, server, id: Some(s.id) };
                }
            }
            _ => {}
        }
        None
    }

    fn new_form(&mut self, server: usize, name: &str) {
        self.dialog = Dialog::Form {
            title: format!("New session on {name}"),
            purpose: Purpose::NewSession(server),
            focus: 0,
            fields: vec![
                field("Name", "chosen from the command", ""),
                field("Directory", "~", ""),
                field("Run", "just a shell, or e.g. claude", ""),
            ],
        };
    }

    fn form_key(
        &mut self,
        code: KeyCode,
        ctrl: bool,
        managers: &[Manager],
        info: &TermInfo,
    ) -> Option<Action> {
        let Dialog::Form { fields, focus, purpose, .. } = &mut self.dialog else { return None };
        let n = fields.len();
        match code {
            KeyCode::Esc => self.dialog = Dialog::None,
            KeyCode::Tab | KeyCode::Down => *focus = (*focus + 1) % n,
            KeyCode::BackTab | KeyCode::Up => *focus = (*focus + n - 1) % n,
            KeyCode::Backspace => {
                fields[*focus].value.pop();
            }
            KeyCode::Char('n') if ctrl && matches!(purpose, Purpose::AddServer) => {
                // The one after the last; it may be gone by now.
                let at = self.nearby.iter().position(|n| Some(n) == self.filled.as_ref());
                let next = at.map_or(0, |i| (i + 1) % self.nearby.len());
                if let Some(n) = self.nearby.get(next) {
                    fields[0].value = n.address();
                    fields[1].value = n.name.clone();
                    fields[2].value = if n.port == 22 { String::new() } else { n.port.to_string() };
                    self.filled = Some(n.clone());
                }
            }
            KeyCode::Char('u') if ctrl => fields[*focus].value.clear(),
            KeyCode::Char(c) if !ctrl => fields[*focus].value.push(c),
            KeyCode::Enter => return self.submit(managers, info),
            _ => {}
        }
        None
    }

    fn submit(&mut self, managers: &[Manager], info: &TermInfo) -> Option<Action> {
        let Dialog::Form { purpose, fields, .. } = &self.dialog else { return None };
        let v: Vec<String> = fields.iter().map(|f| f.value.trim().to_owned()).collect();
        // On failure the form stays open so nothing has to be retyped.
        match purpose {
            Purpose::NewSession(server) => {
                let server = *server;
                let req = new_session(v[0].clone(), v[1].clone(), v[2].clone(), info);
                match wait(managers[server].call(Request::Create(req))) {
                    Ok(Reply::Created(s)) => {
                        self.dialog = Dialog::None;
                        return Some(Action::Attach { server, id: s.id, name: s.name });
                    }
                    Ok(_) => self.say("unexpected reply"),
                    Err(e) => self.say(format!("{e:#}")),
                }
            }
            Purpose::Rename(server, id) => {
                let (server, id) = (*server, *id);
                match wait(managers[server].call(Request::Rename { id, name: v[0].clone() })) {
                    Ok(_) => self.dialog = Dialog::None,
                    Err(e) => self.say(format!("{e:#}")),
                }
            }
            Purpose::AddServer => {
                let port = match v[2].as_str() {
                    "" => None,
                    p => match p.parse::<u16>() {
                        Ok(p) if p > 0 => Some(p),
                        _ => {
                            self.say("port must be a number from 1 to 65535");
                            return None;
                        }
                    },
                };
                let s = Server::typed(&v[1], &v[0], port);
                let taken = managers.iter().any(|m| m.target.name() == s.name);
                match s.check() {
                    Err(e) => self.say(e.to_string()),
                    Ok(()) if taken => self.say(format!("there is already a server named \"{}\"", s.name)),
                    Ok(()) => {
                        self.dialog = Dialog::None;
                        return Some(Action::AddServer(s));
                    }
                }
            }
        }
        None
    }

    fn confirm_key(&mut self, code: KeyCode, managers: &[Manager]) -> Option<Action> {
        let Dialog::Confirm { server, id, .. } = self.dialog else { return None };
        self.dialog = Dialog::None;
        if !matches!(code, KeyCode::Char('y' | 'Y')) {
            return None;
        }
        match id {
            None => return Some(Action::RemoveServer(managers[server].target.name().to_owned())),
            Some(id) => {
                if let Err(e) = wait(managers[server].call(Request::Kill { id })) {
                    self.say(format!("{e:#}"));
                }
                self.selected = Some(Key { server: managers[server].target.name().into(), session: None });
            }
        }
        None
    }

    fn draw(&mut self, f: &mut Frame, managers: &[Manager], views: &[View], rows: &[Row], index: usize) {
        let [head, body, foot] =
            Layout::vertical([Constraint::Length(2), Constraint::Min(1), Constraint::Length(1)])
                .horizontal_margin(1)
                .areas(f.area());
        let mut title = vec!["tether".bold().fg(Color::Cyan)];
        if !self.nearby.is_empty() {
            title.push(format!("   on this network: {} · a to add", names(&self.nearby)).dark_gray());
        }
        f.render_widget(Line::from(title), head);

        let width = body.width as usize;
        let name_width = rows
            .iter()
            .filter_map(|r| r.session.as_ref())
            .map(|s| s.name.width())
            .max()
            .unwrap_or(0)
            .clamp(8, 32);
        let items = rows.iter().map(|r| {
            ListItem::new(match &r.session {
                None => server_line(&managers[r.server].target, &views[r.server]),
                Some(s) => session_line(s, views[r.server].status == Status::Online, name_width, width),
            })
        });
        self.list.select(Some(index));
        let list = List::new(items).highlight_style(Style::new().bg(Color::Indexed(238)));
        f.render_stateful_widget(list, body, &mut self.list);

        let footer = match &self.notice {
            Some((t, _)) => Line::from(t.clone().yellow()),
            None => Line::from(
                match rows[index].session {
                    Some(_) => "enter attach · n new · r rename · x kill · a add server · q quit",
                    None => "enter/n new session · a add server · D remove server · R refresh · q quit",
                }
                .dark_gray(),
            ),
        };
        f.render_widget(footer, foot);

        match &self.dialog {
            Dialog::None => {}
            Dialog::Form { title, fields, focus, purpose } => {
                let offer = matches!(purpose, Purpose::AddServer) && !self.nearby.is_empty();
                let inner = popup(f, title, 64, fields.len() as u16 + 2 + offer as u16);
                let label = fields.iter().map(|x| x.label.len()).max().unwrap_or(0) + 2;
                let room = (inner.width as usize).saturating_sub(label + 1);
                for (i, x) in fields.iter().enumerate() {
                    let area = Rect { y: inner.y + i as u16, height: 1, ..inner }.intersection(f.area());
                    let mut shown = x.value.as_str();
                    while shown.width() > room {
                        shown = &shown[shown.chars().next().map_or(0, char::len_utf8)..];
                    }
                    let name = Span::raw(format!("{:label$}", x.label));
                    let name = if i == *focus { name.fg(Color::Cyan).bold() } else { name };
                    let value = if x.value.is_empty() { x.hint.dark_gray() } else { shown.into() };
                    f.render_widget(Line::from(vec![name, value]), area);
                    if i == *focus {
                        f.set_cursor_position((area.x + (label + shown.width()) as u16, area.y));
                    }
                }
                let y = inner.y + fields.len() as u16 + 1;
                let area = Rect { y, height: 1, ..inner }.intersection(f.area());
                f.render_widget("enter confirm · tab next field · esc cancel".dark_gray(), area);
                if offer {
                    let area = Rect { y: y + 1, ..area }.intersection(f.area());
                    let text = format!("ctrl-n fill in from this network: {}", names(&self.nearby));
                    f.render_widget(text.fg(Color::Cyan), area);
                }
            }
            Dialog::Confirm { text, .. } => {
                let inner = popup(f, "Are you sure?", 64, 4);
                let p = Paragraph::new(vec![
                    Line::from(text.as_str()),
                    Line::from(""),
                    "y yes · any other key no".dark_gray().into(),
                ])
                .wrap(ratatui::widgets::Wrap { trim: true });
                f.render_widget(p, inner);
            }
        }
    }
}

fn names(all: &[Nearby]) -> String {
    all.iter().map(|n| n.name.as_str()).collect::<Vec<_>>().join(", ")
}

fn field(label: &'static str, hint: &'static str, value: &str) -> Field {
    Field { label, hint, value: value.to_owned() }
}

fn rows(views: &[View]) -> Vec<Row> {
    let mut rows = vec![];
    for (server, v) in views.iter().enumerate() {
        rows.push(Row { server, session: None });
        rows.extend(v.sessions.iter().map(|s| Row { server, session: Some(s.clone()) }));
    }
    rows
}

fn server_line(t: &Target, v: &View) -> Line<'static> {
    let place = match t {
        Target::Local => clean(&v.host, 60),
        Target::Ssh { server, .. } => server.ssh.clone(),
    };
    let (dot, note) = match &v.status {
        Status::Online if v.sessions.is_empty() => ("●".green(), "no sessions".dark_gray()),
        Status::Online => ("●".green(), "".into()),
        Status::Connecting => ("○".yellow(), "connecting…".yellow()),
        Status::Offline(e) => ("○".red(), clean(e, 200).red()),
    };
    Line::from(vec![
        dot,
        " ".into(),
        t.name().to_owned().bold(),
        "  ".into(),
        place.dark_gray(),
        "  ".into(),
        note,
    ])
}

fn session_line(s: &SessionInfo, online: bool, name_width: usize, width: usize) -> Line<'static> {
    let mut name = clean(&s.name, name_width);
    name.push_str(&" ".repeat(name_width.saturating_sub(name.width())));
    let mark = if s.attention { "  ◆ ".yellow() } else { "    ".into() };
    let what = match (s.title.is_empty(), s.command.is_empty()) {
        (false, _) => &s.title,
        (true, false) => &s.command,
        _ => &s.cwd,
    };
    let right = match s.exited {
        Some(c) => format!("ended ({c})"),
        None if s.attached > 0 => "attached".into(),
        None => ago(s.idle_secs),
    };
    let room = width.saturating_sub(4 + name_width + 2 + 2 + right.width());
    let mut what = clean(what, 300);
    while what.width() > room {
        what.pop();
    }
    what.push_str(&" ".repeat(room.saturating_sub(what.width())));
    let right = match s.exited {
        Some(_) => right.red(),
        None if s.attached > 0 => right.green(),
        None => right.dark_gray(),
    };
    let name = if s.unread { name.bold().italic() } else { name.into() };
    let line = Line::from(vec![mark, name, "  ".into(), what.dark_gray(), "  ".into(), right]);
    if online { line } else { line.dim() }
}

pub fn ago(secs: u64) -> String {
    match secs {
        0..5 => "active".into(),
        5..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

fn popup(f: &mut Frame, title: &str, width: u16, height: u16) -> Rect {
    let a = f.area();
    let (w, h) = ((width + 4).min(a.width), (height + 2).min(a.height));
    let area = Rect { x: (a.width - w) / 2, y: (a.height - h) / 3, width: w, height: h };
    let block = Block::bordered()
        .title(format!(" {title} "))
        .border_style(Style::new().fg(Color::Cyan))
        .padding(Padding::horizontal(1));
    let inner = block.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(block, area);
    inner
}
