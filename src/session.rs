//! One program on a pseudo-terminal, kept alive by the daemon.

use crate::paths;
use crate::proto::{NewSession, SessionId, SessionInfo};
use crate::screen::{Screen, Size, TermInfo, clean};
use anyhow::{Context, Result, bail};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Output kept for byte-exact resume. Beyond this, clients get a snapshot.
const LOG_LIMIT: usize = 8 * 1024 * 1024;
/// Clients whose input position is remembered per session.
const MAX_CLIENTS: usize = 64;

/// The tail of an endless byte stream, addressed by absolute offset.
#[derive(Default)]
pub struct Log {
    start: u64,
    buf: VecDeque<u8>,
}

impl Log {
    fn push(&mut self, data: &[u8]) {
        self.buf.extend(data);
        let excess = self.buf.len().saturating_sub(LOG_LIMIT);
        self.buf.drain(..excess);
        self.start += excess as u64;
    }
    pub fn end(&self) -> u64 {
        self.start + self.buf.len() as u64
    }
    pub fn holds(&self, offset: u64) -> bool {
        (self.start..=self.end()).contains(&offset)
    }
    /// Up to `max` bytes at `offset`, or `None` if they are gone.
    pub fn read(&self, offset: u64, max: usize) -> Option<Vec<u8>> {
        if !self.holds(offset) {
            return None;
        }
        let at = (offset - self.start) as usize;
        let end = self.buf.len().min(at + max);
        Some(self.buf.range(at..end).copied().collect())
    }
}

pub struct Client {
    /// Input delivered so far, as a position in what the client typed.
    pub input: u64,
    /// The connection now serving this client; older ones must stop.
    pub conn: u64,
    used: Instant,
}

pub struct State {
    pub name: String,
    pub screen: Screen,
    pub log: Log,
    pub exited: Option<i32>,
    pub clients: HashMap<u64, Client>,
    pub attached: u32,
    attention: bool,
    active: Instant,
    master: Box<dyn MasterPty + Send>,
}

pub struct Session {
    pub id: SessionId,
    command: String,
    cwd: String,
    pid: Option<i32>,
    state: Mutex<State>,
    /// Bumped whenever attached clients may have something to do.
    changed: watch::Sender<()>,
    input: std::sync::mpsc::Sender<Vec<u8>>,
    backlog: Arc<AtomicUsize>,
}

impl Session {
    pub fn spawn(id: SessionId, name: String, req: NewSession) -> Result<Arc<Session>> {
        let size = req.size.clamped();
        let account = paths::account();
        let cwd = expand_dir(&req.cwd, &account.home)?;
        let command = req.command.trim().to_owned();
        if command.chars().any(char::is_control) {
            bail!("the command must be a single line");
        }

        let pty = native_pty_system().openpty(pty_size(size)).context("opening a terminal")?;
        let mut cmd = CommandBuilder::new(&account.shell);
        cmd.arg("-l");
        cmd.cwd(&cwd);
        set_env(&mut cmd, &account, &name, id, &req.env);
        let mut child = pty.slave.spawn_command(cmd).context("starting the shell")?;
        drop(pty.slave);
        let pid = child.process_id().map(|p| p as i32);
        let mut reader = pty.master.try_clone_reader()?;
        let mut writer = pty.master.take_writer()?;

        let mut screen = Screen::new(size, true);
        screen.set_info(req.term);
        let (input, input_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let session = Arc::new(Session {
            id,
            command: command.clone(),
            cwd,
            pid,
            state: Mutex::new(State {
                name,
                screen,
                log: Log::default(),
                exited: None,
                clients: HashMap::new(),
                attached: 0,
                attention: false,
                active: Instant::now(),
                master: pty.master,
            }),
            changed: watch::Sender::new(()),
            input,
            backlog: Arc::default(),
        });

        let backlog = session.backlog.clone();
        std::thread::spawn(move || {
            for data in input_rx {
                let ok = writer.write_all(&data).and_then(|_| writer.flush()).is_ok();
                backlog.fetch_sub(data.len(), Ordering::Relaxed);
                if !ok {
                    break;
                }
            }
        });

        let (eof, at_eof) = std::sync::mpsc::channel::<()>();
        let s = session.clone();
        std::thread::spawn(move || {
            let _eof = eof;
            let mut buf = vec![0; 64 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => s.output(&buf[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });

        let s = session.clone();
        std::thread::spawn(move || {
            let code = child.wait().map_or(-1, |st| st.exit_code() as i32);
            // Collect final output, but do not wait for background processes
            // that still hold the terminal open.
            let _ = at_eof.recv_timeout(Duration::from_millis(500));
            s.lock().exited = Some(code);
            s.notify();
        });

        // Typed rather than run directly, so the session returns to a normal
        // prompt when the command ends.
        if !command.is_empty() {
            session.write(format!("{command}\r").into_bytes());
        }
        Ok(session)
    }

    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn output(&self, data: &[u8]) {
        let mut st = self.lock();
        let mut out = Vec::with_capacity(data.len());
        st.screen.process(data, &mut out);
        st.log.push(&out);
        st.active = Instant::now();
        if st.screen.take_attention() && st.attached == 0 {
            st.attention = true;
        }
        let replies = st.screen.take_replies();
        drop(st);
        if !replies.is_empty() {
            self.write(replies);
        }
        self.notify();
    }

    pub fn write(&self, data: Vec<u8>) {
        self.backlog.fetch_add(data.len(), Ordering::Relaxed);
        let _ = self.input.send(data);
    }

    /// Bytes the program has not read yet.
    pub fn backlog(&self) -> usize {
        self.backlog.load(Ordering::Relaxed)
    }

    pub fn notify(&self) {
        self.changed.send_replace(());
    }

    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.changed.subscribe()
    }

    /// End the program: hang up as a closing terminal would, then insist.
    pub fn kill(self: &Arc<Self>) {
        let Some(pid) = self.pid else { return };
        if self.lock().exited.is_some() {
            return;
        }
        let foreground = self.lock().master.process_group_leader();
        // SAFETY: plain signal delivery; the child is unreaped, so its pid is ours.
        unsafe {
            if let Some(fg) = foreground.filter(|&fg| fg > 1 && fg != pid) {
                libc::kill(-fg, libc::SIGHUP);
            }
            libc::kill(-pid, libc::SIGHUP);
        }
        let s = self.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(3));
            if s.lock().exited.is_none() {
                // SAFETY: as above.
                unsafe { libc::kill(-pid, libc::SIGKILL) };
            }
        });
    }

    pub fn info(&self) -> SessionInfo {
        let st = self.lock();
        SessionInfo {
            id: self.id,
            name: st.name.clone(),
            title: st.screen.title().to_owned(),
            command: self.command.clone(),
            cwd: self.cwd.clone(),
            idle_secs: st.active.elapsed().as_secs(),
            attached: st.attached,
            attention: st.attention,
            exited: st.exited,
        }
    }
}

impl State {
    pub fn resize(&mut self, size: Size) {
        let size = size.clamped();
        if size != self.screen.size() {
            self.screen.resize(size);
            let _ = self.master.resize(pty_size(size));
        }
    }

    pub fn seen(&mut self, term: TermInfo) {
        self.attention = false;
        self.screen.set_info(term);
    }

    /// Make `conn` the connection of `client`, returning its input position.
    pub fn claim(&mut self, client: u64, conn: u64, input_base: u64) -> u64 {
        if !self.clients.contains_key(&client) && self.clients.len() >= MAX_CLIENTS {
            let oldest = self.clients.iter().min_by_key(|(_, c)| c.used).map(|(&id, _)| id);
            self.clients.remove(&oldest.unwrap());
        }
        let c =
            self.clients.entry(client).or_insert(Client { input: input_base, conn, used: Instant::now() });
        c.conn = conn;
        c.used = Instant::now();
        c.input
    }

    /// The part of `data` not delivered before, or an error if some is missing.
    pub fn accept_input(&mut self, client: u64, offset: u64, data: Vec<u8>) -> Result<Vec<u8>> {
        let c = self.clients.get_mut(&client).context("unknown client")?;
        if offset > c.input {
            bail!("input is missing");
        }
        let known = (c.input - offset) as usize;
        if known >= data.len() {
            return Ok(vec![]);
        }
        c.input = offset + data.len() as u64;
        c.used = Instant::now();
        Ok(data[known..].to_vec())
    }
}

fn pty_size(s: Size) -> PtySize {
    PtySize { rows: s.rows, cols: s.cols, pixel_width: 0, pixel_height: 0 }
}

fn expand_dir(dir: &str, home: &str) -> Result<String> {
    let dir = dir.trim();
    let path = match dir {
        "" | "~" => home.to_owned(),
        _ => match dir.strip_prefix("~/") {
            Some(rest) => format!("{home}/{rest}"),
            None if dir.starts_with('/') => dir.to_owned(),
            None => format!("{home}/{dir}"),
        },
    };
    if !std::path::Path::new(&path).is_dir() {
        bail!("no such directory: {}", clean(&path, 200));
    }
    Ok(path)
}

/// Build a login-like environment instead of leaking whatever the daemon was
/// started from (another Claude Code session, say) into every session.
fn set_env(cmd: &mut CommandBuilder, acc: &paths::Account, name: &str, id: u64, client: &[(String, String)]) {
    cmd.env_clear();
    // An agent socket forwarded over ssh dies with that connection.
    let over_ssh = std::env::var_os("SSH_CONNECTION").is_some();
    for k in ["PATH", "TMPDIR", "XDG_RUNTIME_DIR", "SSH_AUTH_SOCK", "LANG", "LC_ALL", "LC_CTYPE", "TZ"] {
        if let Some(v) = std::env::var_os(k)
            && !(k == "SSH_AUTH_SOCK" && over_ssh)
        {
            cmd.env(k, v);
        }
    }
    cmd.env("HOME", &acc.home);
    cmd.env("USER", &acc.name);
    cmd.env("LOGNAME", &acc.name);
    cmd.env("SHELL", &acc.shell);
    cmd.env("COLORTERM", "truecolor");
    for (k, v) in client {
        if CLIENT_ENV.contains(&k.as_str()) && v.len() < 200 && !v.contains('\0') {
            cmd.env(k, v);
        }
    }
    cmd.env("TERM", "xterm-256color");
    cmd.env("TETHER_SESSION", format!("{id:016x}"));
    cmd.env("TETHER_SESSION_NAME", name);
}

/// Variables describing the user's terminal and language, taken from the client.
pub const CLIENT_ENV: &[&str] =
    &["COLORTERM", "TERM_PROGRAM", "TERM_PROGRAM_VERSION", "LANG", "LC_ALL", "LC_CTYPE"];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_keeps_absolute_offsets() {
        let mut l = Log::default();
        l.push(b"hello");
        assert_eq!(l.read(1, 3).unwrap(), b"ell");
        assert_eq!(l.read(5, 3).unwrap(), b"");
        assert!(l.read(6, 1).is_none());
        l.push(&vec![b'x'; LOG_LIMIT]);
        assert!(l.read(4, 1).is_none());
        assert_eq!(l.end(), 5 + LOG_LIMIT as u64);
        assert_eq!(l.read(l.end() - 1, 9).unwrap(), b"x");
    }
}
