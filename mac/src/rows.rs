//! The rows of the sidebar.

use tether::manager::{Status, View};
use tether::nearby::Nearby;
use tether_core::proto::{SessionId, SessionInfo};
use tether_core::screen::clean;

#[derive(Clone, PartialEq, Debug)]
pub struct Row {
    /// Empty for what is not about a server in the list.
    pub server: String,
    pub kind: Kind,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Kind {
    Server,
    /// `stale`: from before the connection was lost.
    Session {
        id: SessionId,
        name: String,
        detail: String,
        attention: bool,
        unread: bool,
        stale: bool,
    },
    /// Why there is nothing to see. `retry`: clicking it tries again.
    Note {
        text: String,
        retry: bool,
    },
    /// After the sessions: a button for a new one.
    Add,
    /// Above the servers found on the local network.
    FoundHeader,
    /// One that could be added.
    Found(Nearby),
}

impl Row {
    pub fn session(&self) -> Option<SessionId> {
        match self.kind {
            Kind::Session { id, .. } => Some(id),
            _ => None,
        }
    }
}

pub fn rows(server: &str, v: &View) -> Vec<Row> {
    let row = |kind| Row { server: server.to_owned(), kind };
    let mut rows = vec![row(Kind::Server)];
    let note = |text: String, retry| row(Kind::Note { text, retry });
    match &v.status {
        Status::Online if v.sessions.is_empty() => rows.push(note("No sessions".into(), false)),
        Status::Online => {}
        Status::Connecting => rows.push(note("Connecting…".into(), false)),
        Status::Offline(e) => {
            rows.push(note(format!("Not connected. Click to try again.\n{}", clean(e, 200)), true));
        }
    }
    let stale = v.status != Status::Online;
    rows.extend(v.sessions.iter().map(|s| {
        row(Kind::Session {
            id: s.id,
            name: clean(&s.name, 64),
            detail: detail(s),
            attention: s.attention,
            unread: s.unread,
            stale,
        })
    }));
    if v.status == Status::Online {
        rows.push(row(Kind::Add));
    }
    rows
}

/// Servers on the local network that are not in the list.
pub fn found(all: Vec<Nearby>) -> Vec<Row> {
    let row = |kind| Row { server: String::new(), kind };
    let header = (!all.is_empty()).then(|| row(Kind::FoundHeader));
    header.into_iter().chain(all.into_iter().map(|n| row(Kind::Found(n)))).collect()
}

fn detail(s: &SessionInfo) -> String {
    let what = [&s.title, &s.command, &s.cwd].into_iter().find(|t| !t.is_empty());
    let what = clean(what.map_or("", |t| t), 100);
    let state = match s.exited {
        Some(c) => format!("ended ({c})"),
        None if s.attached > 0 => "attached".into(),
        None => ago(s.idle_secs),
    };
    if what.is_empty() { state } else { format!("{state} · {what}") }
}

/// Coarse, so that the list seldom changes.
fn ago(secs: u64) -> String {
    match secs {
        0..60 => "active".into(),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86400 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86400),
    }
}

/// Sessions that rang while nobody was attached.
pub fn waiting(rows: &[Row]) -> usize {
    rows.iter().filter(|r| matches!(r.kind, Kind::Session { attention: true, .. })).count()
}

/// The session `by` places after the current one, going round. Without a
/// current one, the first or last.
pub fn neighbour(rows: &[Row], current: Option<(&str, SessionId)>, by: isize) -> Option<usize> {
    let sessions: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].session().is_some()).collect();
    let is = |r: &Row| current.is_some_and(|(s, id)| r.server == s && r.session() == Some(id));
    let next = match sessions.iter().position(|&i| is(&rows[i])) {
        Some(at) => (at as isize + by).rem_euclid(sessions.len() as isize) as usize,
        None if by > 0 => 0,
        None => sessions.len().checked_sub(1)?,
    };
    sessions.get(next).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: u64, title: &str, attention: bool) -> SessionInfo {
        SessionInfo {
            id,
            name: format!("s{id}"),
            title: title.into(),
            command: "vim".into(),
            cwd: "/".into(),
            idle_secs: 7200,
            attached: 0,
            attention,
            exited: None,
            unread: false,
        }
    }

    fn view(status: Status, sessions: Vec<SessionInfo>) -> View {
        View { status, host: "h".into(), sessions }
    }

    #[test]
    fn a_lost_server_keeps_its_sessions_in_view() {
        let r = rows("a", &view(Status::Offline("no\x1b route".into()), vec![session(1, "", true)]));
        assert_eq!(r[0].kind, Kind::Server);
        let text = "Not connected. Click to try again.\nno route".into();
        assert_eq!(r[1].kind, Kind::Note { text, retry: true });
        let Kind::Session { detail, stale: true, .. } = &r[2].kind else { panic!("{r:?}") };
        assert_eq!(detail, "2h ago · vim");
        assert_eq!(waiting(&r), 1);
    }

    #[test]
    fn found_servers_have_a_header() {
        assert!(found(vec![]).is_empty());
        let n = Nearby::new(&tether::nearby::host(1), 22, "box", "me").unwrap();
        let r = found(vec![n.clone()]);
        assert_eq!((&r[0].kind, &r[1].kind), (&Kind::FoundHeader, &Kind::Found(n)));
        assert_eq!(neighbour(&r, None, 1), None);
    }

    #[test]
    fn stepping_through_sessions() {
        let mut r = rows("a", &view(Status::Online, vec![session(1, "", false), session(2, "", false)]));
        r.extend(rows("b", &view(Status::Online, vec![])));
        r.extend(rows("c", &view(Status::Online, vec![session(1, "", false)])));
        // Header, 1, 2, add, header, note, add, header, 1, add.
        assert_eq!(r[3].kind, Kind::Add);
        assert_eq!(neighbour(&r, Some(("a", 2)), 1), Some(8));
        assert_eq!(neighbour(&r, Some(("c", 1)), 1), Some(1));
        assert_eq!(neighbour(&r, Some(("a", 1)), -1), Some(8));
        assert_eq!(neighbour(&r, None, 1), Some(1));
        assert_eq!(neighbour(&r, None, -1), Some(8));
        assert_eq!(neighbour(&rows("a", &view(Status::Connecting, vec![])), None, 1), None);
    }
}
