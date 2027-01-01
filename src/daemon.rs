//! The per-user daemon that owns all sessions on a machine. It listens only on
//! a Unix socket; remote clients reach it through `tether proxy` over SSH.

use crate::config::Config;
use crate::paths;
use crate::proto::*;
use crate::screen::clean;
use crate::session::{Session, expand_dir};
use crate::store;
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Notify;
use tokio::time::Instant;

type Conn = Link<Reply, Request>;

#[derive(Default)]
struct Daemon {
    sessions: Mutex<HashMap<SessionId, Arc<Session>>>,
    /// Whether sessions are kept on disk. Held while writing or deleting there,
    /// so a forgotten session is not written back.
    disk: Mutex<bool>,
    save_now: Notify,
    /// A client asked the daemon to stop.
    stop_now: Notify,
    stopping: AtomicBool,
    broadcast: Mutex<Option<tokio::task::AbortHandle>>,
}

/// How often to look for changes worth saving.
const SAVE_EVERY: Duration = Duration::from_secs(5);

static NEXT_CONN: AtomicU64 = AtomicU64::new(1);

pub async fn run() -> Result<()> {
    let socket = paths::socket()?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(paths::state_dir()?.join("daemon.lock"))?;
    // SAFETY: valid descriptor, held open until the process ends.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        bail!("a tether daemon is already running");
    }
    raise_file_limit();
    let daemon = Arc::new(Daemon::default());
    // Before listening, so no client sees an incomplete list.
    daemon.restore();
    // Holding the lock means any existing socket is stale.
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).with_context(|| socket.display().to_string())?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    eprintln!("tether daemon {} listening on {}", env!("CARGO_PKG_VERSION"), socket.display());

    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    // systemd sends this right after SIGTERM to a daemon started from a login
    // session. It must not cut the final save short.
    let mut hup = signal(SignalKind::hangup())?;
    *daemon.broadcast.lock().unwrap() = Some(tokio::spawn(tether::nearby::broadcast()).abort_handle());
    let d = daemon.clone();
    tokio::spawn(async move {
        loop {
            let _ = tokio::time::timeout(SAVE_EVERY, d.save_now.notified()).await;
            let d = d.clone();
            let _ = tokio::task::spawn_blocking(move || d.save(false)).await;
        }
    });
    loop {
        let accepted = tokio::select! {
            a = listener.accept() => a,
            _ = term.recv() => break,
            _ = int.recv() => break,
            _ = hup.recv() => break,
            _ = daemon.stop_now.notified() => break,
        };
        match accepted {
            Ok((stream, _)) => {
                let d = daemon.clone();
                tokio::spawn(async move {
                    if let Err(e) = d.serve(stream).await {
                        eprintln!("connection: {e:#}");
                    }
                });
            }
            Err(e) => {
                eprintln!("accept: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
    let _ = std::fs::remove_file(&socket);
    daemon.stop_broadcast();
    daemon.stop().await;
    Ok(())
}

fn raise_file_limit() {
    // SAFETY: plain calls with a valid struct.
    unsafe {
        let mut l: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) == 0 && l.rlim_cur < 4096 {
            l.rlim_cur = l.rlim_max.min(4096);
            libc::setrlimit(libc::RLIMIT_NOFILE, &l);
        }
    }
}

impl Daemon {
    fn stop_broadcast(&self) {
        if let Some(b) = self.broadcast.lock().unwrap().take() {
            b.abort();
        }
    }

    /// Bring back the sessions of the previous daemon.
    fn restore(&self) {
        let keep = match Config::load() {
            Ok(c) => c.save_sessions,
            Err(e) => {
                eprintln!("not saving or restoring sessions: {e:#}");
                return;
            }
        };
        *self.disk.lock().unwrap() = keep;
        if !keep {
            if let Err(e) = store::delete_all() {
                eprintln!("deleting saved sessions: {e:#}");
            }
            return;
        }
        for (id, saved, history) in store::load().unwrap_or_else(|e| {
            eprintln!("reading saved sessions: {e:#}");
            vec![]
        }) {
            let name = saved.name.clone();
            match Session::restore(id, saved, &history) {
                Ok(s) => {
                    self.sessions.lock().unwrap().insert(id, s);
                }
                Err(e) => eprintln!("restoring \"{name}\": {e:#}"),
            }
        }
    }

    fn save(&self, last: bool) {
        // Once stopping, only the final save counts: the programs are going away.
        if self.stopping.load(Ordering::SeqCst) && !last {
            return;
        }
        let all: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();
        for s in all {
            if !last {
                s.observe();
            }
            let disk = self.disk.lock().unwrap();
            // Checked again under the lock, as the daemon may have begun stopping.
            let stale = self.stopping.load(Ordering::SeqCst) && !last;
            if !*disk || stale || !self.sessions.lock().unwrap().contains_key(&s.id) {
                continue;
            }
            if let Err(e) = s.save(last) {
                eprintln!("saving a session: {e:#}");
            }
        }
    }

    /// Save everything, then let the programs end properly.
    async fn stop(self: Arc<Self>) {
        self.stopping.store(true, Ordering::SeqCst);
        let all: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();
        // Hang up on clients first: they would take the programs' end for the
        // session's, and have it deleted.
        all.iter().for_each(|s| s.notify());
        let d = self.clone();
        let _ = tokio::task::spawn_blocking(move || d.save(true)).await;
        all.iter().for_each(|s| s.kill());
        let deadline = Instant::now() + Duration::from_secs(4);
        while all.iter().any(|s| s.alive()) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn forget(&self, id: SessionId) {
        let disk = self.disk.lock().unwrap();
        if *disk {
            store::delete(id);
        }
    }

    async fn serve(&self, stream: UnixStream) -> Result<()> {
        // The directory is already private; this also covers a mistake there.
        if stream.peer_cred()?.uid() != paths::uid() {
            bail!("refused another user");
        }
        let (r, w) = stream.into_split();
        let mut conn: Conn = Link::new(r, w);
        let version = match tokio::time::timeout(IDLE_LIMIT, conn.rx.recv()).await {
            Ok(Some(Request::Hello { version })) => {
                let spoken = version.min(VERSION);
                conn.tx.send(Reply::Hello { version: spoken.max(MIN_VERSION), host: paths::hostname() })?;
                if spoken < MIN_VERSION {
                    return Ok(());
                }
                spoken
            }
            _ => return Ok(()),
        };
        while let Ok(Some(req)) = tokio::time::timeout(IDLE_LIMIT, conn.rx.recv()).await {
            if self.stopping.load(Ordering::SeqCst) {
                return Ok(());
            }
            if let Request::Attach(a) = req {
                match self.get(a.id) {
                    Ok(s) => return self.attached(conn, s, a, version).await,
                    Err(e) => conn.tx.send(Reply::Error(e.to_string()))?,
                }
                continue;
            }
            if let Request::Shutdown = req {
                // Nothing is ending yet, so this sees what is really running.
                let all: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();
                all.iter().for_each(|s| s.observe());
                conn.tx.send(Reply::Ok)?;
                self.stop_now.notify_one();
                // The client waits for the connection to close with the process.
                return std::future::pending().await;
            }
            let reply = self.handle(req).unwrap_or_else(|e| Reply::Error(format!("{e:#}")));
            conn.tx.send(match reply {
                Reply::Sessions(sessions) if version >= 4 => {
                    let unread = sessions.iter().filter(|s| s.unread).map(|s| s.id).collect();
                    Reply::Listed { sessions, unread }
                }
                reply => reply,
            })?;
        }
        Ok(())
    }

    fn get(&self, id: SessionId) -> Result<Arc<Session>> {
        self.sessions.lock().unwrap().get(&id).cloned().context("that session no longer exists")
    }

    fn handle(&self, req: Request) -> Result<Reply> {
        Ok(match req {
            Request::Ping => Reply::Pong,
            Request::List => {
                let all: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();
                let mut list: Vec<_> = all.iter().map(|s| s.info()).collect();
                list.sort_by_key(|s| s.name.to_lowercase());
                Reply::Sessions(list)
            }
            Request::Create(req) => {
                let mut sessions = self.sessions.lock().unwrap();
                let name = if req.name.trim().is_empty() {
                    auto_name(&sessions, &default_name(&req, &paths::account().home)?)
                } else {
                    check_name(&sessions, &req.name, None)?
                };
                let id = random_id();
                let s = Session::spawn(id, name, req)?;
                sessions.insert(id, s.clone());
                self.save_now.notify_one();
                Reply::Created(s.info())
            }
            Request::Rename { id, name } => {
                let sessions = self.sessions.lock().unwrap();
                let name = check_name(&sessions, &name, Some(id))?;
                let s = sessions.get(&id).context("that session no longer exists")?;
                s.lock().name = name;
                s.notify();
                self.save_now.notify_one();
                Reply::Ok
            }
            Request::Kill { id } => {
                let removed = self.sessions.lock().unwrap().remove(&id);
                if let Some(s) = removed {
                    s.kill();
                }
                self.forget(id);
                Reply::Ok
            }
            _ => bail!("not attached to a session"),
        })
    }
}

fn check_name(all: &HashMap<SessionId, Arc<Session>>, name: &str, me: Option<SessionId>) -> Result<String> {
    let name = clean(name.trim(), 64);
    if name.is_empty() {
        bail!("a session needs a name");
    }
    if all.values().any(|s| Some(s.id) != me && s.lock().name == name) {
        bail!("there is already a session named \"{name}\"");
    }
    Ok(name)
}

/// The directory's name, or the command's for a session in the home directory,
/// which says nothing about it.
fn default_name(req: &NewSession, home: &str) -> Result<String> {
    let dir = PathBuf::from(expand_dir(&req.cwd, home)?);
    if dir != Path::new(home)
        && let Some(name) = dir.file_name()
    {
        return Ok(clean(&name.to_string_lossy(), 40));
    }
    let word = req.command.split_whitespace().next().unwrap_or("shell");
    Ok(clean(word.rsplit('/').next().unwrap_or(word), 40))
}

/// `base`, with a number if that is taken.
fn auto_name(all: &HashMap<SessionId, Arc<Session>>, base: &str) -> String {
    (1..)
        .map(|n| if n == 1 { base.to_owned() } else { format!("{base}-{n}") })
        .find_map(|n| check_name(all, &n, None).ok())
        .unwrap()
}

/// Counts an attached client for as long as it exists.
struct Presence(Arc<Session>);

impl Drop for Presence {
    fn drop(&mut self) {
        self.0.lock().attached -= 1;
    }
}

impl Daemon {
    async fn attached(&self, mut conn: Conn, s: Arc<Session>, a: Attach, version: u32) -> Result<()> {
        let me = NEXT_CONN.fetch_add(1, Ordering::Relaxed);
        let mut changed = s.subscribe();
        let mut size = a.size;
        // Next output byte to send; `None` when only a snapshot will do.
        let mut cursor;
        let mut name;
        let _presence;
        {
            let mut st = s.lock();
            let input_offset = st.claim(a.client, me, a.input_base);
            st.attached += 1;
            _presence = Presence(s.clone());
            st.seen(a.term);
            st.resize(size);
            cursor = a.resume.filter(|&o| st.log.holds(o));
            name = st.name.clone();
            if version >= 2 {
                conn.tx.send(Reply::Instance(s.instance))?;
            }
            conn.tx.send(Reply::Attached { name: name.clone(), input_offset, ended: st.exited.is_some() })?;
        }
        // Any earlier connection of this client should notice it was replaced.
        s.notify();
        let mut acked = cursor.unwrap_or(0);
        let mut last_heard = Instant::now();
        let mut told_exit = false;

        loop {
            // Send whatever the window allows.
            loop {
                if self.stopping.load(Ordering::SeqCst) {
                    return Ok(());
                }
                let mut st = s.lock();
                if st.clients.get(&a.client).is_none_or(|c| c.conn != me) {
                    return Ok(());
                }
                if st.name != name {
                    name = st.name.clone();
                    conn.tx.send(Reply::Renamed(name.clone()))?;
                }
                match cursor.and_then(|c| Some((c, st.log.read(c, CHUNK)?))) {
                    None => {
                        let offset = st.log.end();
                        let data = st.screen.snapshot();
                        drop(st);
                        let mut parts = data.chunks(CHUNK).peekable();
                        while let Some(p) = parts.next() {
                            let done = parts.peek().is_none();
                            conn.tx.send(Reply::Snapshot { offset, data: p.to_vec(), done })?;
                        }
                        cursor = Some(offset);
                        acked = offset;
                    }
                    Some((at, data)) => {
                        if data.is_empty() {
                            if let Some(code) = st.exited
                                && !told_exit
                            {
                                conn.tx.send(Reply::Exited(code))?;
                                told_exit = true;
                            }
                            break;
                        }
                        if at - acked >= WINDOW {
                            break;
                        }
                        cursor = Some(at + data.len() as u64);
                        conn.tx.send(Reply::Output { offset: at, data })?;
                    }
                }
            }

            let busy = s.backlog() > 1024 * 1024;
            tokio::select! {
                // Stop reading input the program is not keeping up with.
                _ = tokio::time::sleep(Duration::from_millis(20)), if busy => {}
                req = conn.rx.recv(), if !busy => {
                    last_heard = Instant::now();
                    match req {
                        None => return Ok(()),
                        Some(Request::Detach) => {
                            s.lock().mark_read();
                            return Ok(());
                        }
                        Some(Request::Input { offset, data }) => {
                            let mut st = s.lock();
                            let data = st.accept_input(a.client, offset, data)?;
                            let upto = st.clients[&a.client].input;
                            // With several clients attached, the one in use sets the size.
                            st.resize(size);
                            if !data.is_empty() {
                                s.write(data);
                            }
                            drop(st);
                            conn.tx.send(Reply::InputAck { offset: upto })?;
                        }
                        Some(Request::OutputAck { offset }) => {
                            acked = acked.max(offset).min(cursor.unwrap_or(0));
                            // If the connection dies, what comes after this is unread.
                            let mut st = s.lock();
                            if acked == st.log.end() {
                                st.mark_read();
                            }
                        }
                        Some(Request::Resize(new)) => {
                            size = new;
                            s.lock().resize(size);
                        }
                        Some(Request::Ping) => conn.tx.send(Reply::Pong)?,
                        Some(req @ (Request::Rename { .. } | Request::Kill { .. })) => {
                            let r = self.handle(req).unwrap_or_else(|e| Reply::Error(format!("{e:#}")));
                            conn.tx.send(r)?;
                        }
                        Some(_) => bail!("unexpected request while attached"),
                    }
                }
                _ = changed.changed() => {}
                _ = tokio::time::sleep_until(last_heard + IDLE_LIMIT), if !busy => return Ok(()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_are_named_after_their_directory() {
        let name = |cwd: &str, command: &str| {
            let (cwd, command) = (cwd.into(), command.into());
            let size = crate::screen::Size { rows: 24, cols: 80 };
            let req =
                NewSession { name: "".into(), cwd, command, env: vec![], size, term: Default::default() };
            default_name(&req, "/home/me").unwrap()
        };
        assert_eq!(name("~/src/api", "claude"), "api");
        assert_eq!(name("src/api/", ""), "api");
        for home in ["", "~", "~/", "/home/me/"] {
            assert_eq!(name(home, "/usr/bin/claude -c"), "claude");
        }
        assert_eq!(name("/", ""), "shell");
    }
}
