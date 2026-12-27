//! The per-user daemon that owns all sessions on a machine. It listens only on
//! a Unix socket; remote clients reach it through `tether proxy` over SSH.

use crate::paths;
use crate::proto::*;
use crate::screen::clean;
use crate::session::Session;
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};
use tokio::time::Instant;

type Conn = Link<Reply, Request>;

#[derive(Default)]
struct Daemon {
    sessions: Mutex<HashMap<SessionId, Arc<Session>>>,
}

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
    // Holding the lock means any existing socket is stale.
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).with_context(|| socket.display().to_string())?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    eprintln!("tether daemon {} listening on {}", env!("CARGO_PKG_VERSION"), socket.display());

    let daemon = Arc::new(Daemon::default());
    loop {
        match listener.accept().await {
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
    async fn serve(&self, stream: UnixStream) -> Result<()> {
        // The directory is already private; this also covers a mistake there.
        if stream.peer_cred()?.uid() != paths::uid() {
            bail!("refused another user");
        }
        let (r, w) = stream.into_split();
        let mut conn: Conn = Link::new(r, w);
        match tokio::time::timeout(IDLE_LIMIT, conn.rx.recv()).await {
            Ok(Some(Request::Hello { version })) => {
                conn.tx.send(Reply::Hello { version: VERSION, host: paths::hostname() })?;
                if version != VERSION {
                    return Ok(());
                }
            }
            _ => return Ok(()),
        }
        while let Ok(Some(req)) = tokio::time::timeout(IDLE_LIMIT, conn.rx.recv()).await {
            if let Request::Attach(a) = req {
                match self.get(a.id) {
                    Ok(s) => return self.attached(conn, s, a).await,
                    Err(e) => conn.tx.send(Reply::Error(e.to_string()))?,
                }
                continue;
            }
            let shutdown = matches!(req, Request::Shutdown);
            let reply = self.handle(req).unwrap_or_else(|e| Reply::Error(format!("{e:#}")));
            conn.tx.send(reply)?;
            if shutdown {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let _ = std::fs::remove_file(paths::socket()?);
                std::process::exit(0);
            }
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
                    auto_name(&sessions, &req.command)
                } else {
                    check_name(&sessions, &req.name, None)?
                };
                let id = random_id();
                let s = Session::spawn(id, name, req)?;
                sessions.insert(id, s.clone());
                Reply::Created(s.info())
            }
            Request::Rename { id, name } => {
                let sessions = self.sessions.lock().unwrap();
                let name = check_name(&sessions, &name, Some(id))?;
                let s = sessions.get(&id).context("that session no longer exists")?;
                s.lock().name = name;
                s.notify();
                Reply::Ok
            }
            Request::Kill { id } => {
                let removed = self.sessions.lock().unwrap().remove(&id);
                if let Some(s) = removed {
                    s.kill();
                }
                Reply::Ok
            }
            Request::Shutdown => {
                for (_, s) in self.sessions.lock().unwrap().drain() {
                    s.kill();
                }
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

fn auto_name(all: &HashMap<SessionId, Arc<Session>>, command: &str) -> String {
    let word = command.split_whitespace().next().unwrap_or("shell");
    let base = clean(word.rsplit('/').next().unwrap_or(word), 40);
    (1..)
        .map(|n| if n == 1 { base.clone() } else { format!("{base}-{n}") })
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
    async fn attached(&self, mut conn: Conn, s: Arc<Session>, a: Attach) -> Result<()> {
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
                        None | Some(Request::Detach) => return Ok(()),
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
