//! One program on a pseudo-terminal, kept alive by the daemon.

use crate::paths;
use crate::proto::{NewSession, SessionId, SessionInfo, random_id};
use crate::screen::{Screen, Size, TermInfo, clean};
use crate::store::{self, Running, Saved, Typed};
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
/// How often a busy session's scrollback is written to disk.
const SAVE_SCREEN_EVERY: Duration = Duration::from_secs(60);
/// A shell that ended this recently may have been killed by the same shutdown
/// that is about to stop the daemon, and should then be restored.
const EXIT_SETTLES: Duration = Duration::from_secs(10);
/// What a restored session shows this soon is the old programs coming back,
/// and nothing new to read.
const RESTORE_SETTLES: Duration = Duration::from_secs(30);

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
    /// The screen's fingerprint when a client last showed it. `None` if it was
    /// unread before a restart, and still is.
    seen: Option<u64>,
    /// Set in a restored session that had been read.
    restored_at: Option<Instant>,
    active: Instant,
    /// Absent if the program had ended before the daemon started.
    master: Option<Box<dyn MasterPty + Send>>,
    cwd: String,
    running: Option<Running>,
    /// `running` is from before a restart, and nothing has taken its place yet.
    /// It must not be forgotten if the next restart comes soon.
    unresumed: bool,
    /// Text for the shell is still waiting for its prompt.
    typing: bool,
    exited_at: Option<Instant>,
    /// Kept to describe the session on disk.
    env: Vec<(String, String)>,
    term: TermInfo,
    on_disk: OnDisk,
}

/// What was last written, to write only changes.
#[derive(Default)]
struct OnDisk {
    saved: Option<Saved>,
    log_end: Option<u64>,
    at: Option<Instant>,
}

pub struct Session {
    pub id: SessionId,
    /// Different each time the session is restored.
    pub instance: u64,
    command: String,
    pid: Option<i32>,
    state: Mutex<State>,
    /// Bumped whenever attached clients may have something to do.
    changed: watch::Sender<()>,
    input: std::sync::mpsc::Sender<Vec<u8>>,
    backlog: Arc<AtomicUsize>,
    log_start: u64,
}

impl Session {
    pub fn spawn(id: SessionId, name: String, req: NewSession) -> Result<Arc<Session>> {
        let command = req.command.trim().to_owned();
        if command.chars().any(char::is_control) {
            bail!("the command must be a single line");
        }
        let cwd = ensure_dir(&req.cwd, &paths::account().home)?;
        // Typed rather than run directly, so the session returns to a normal
        // prompt when the command ends.
        let typed = (!command.is_empty()).then(|| Typed { text: command.clone(), run: true });
        let saved = Saved {
            name,
            command,
            cwd,
            size: req.size.clamped(),
            env: req.env,
            term: req.term.sanitized(),
            exited: None,
            running: None,
            log_start: 0,
            unread: false,
        };
        Session::start(id, saved, &[], typed)
    }

    /// Bring back a session from before the daemon last stopped.
    pub fn restore(id: SessionId, mut saved: Saved, history: &[u8]) -> Result<Arc<Session>> {
        // Clients still hold offsets into the old output. Start far beyond them,
        // so they are told to redraw instead of resuming in the wrong place.
        saved.log_start = saved.log_start.wrapping_add(1 << 40);
        let mut screen = history.to_vec();
        if saved.exited.is_some() {
            return Session::ended(id, saved, &screen);
        }
        screen.extend_from_slice(b"\x1b[0;2m-- restored after a restart --\x1b[0m\r\n");
        if !std::path::Path::new(&saved.cwd).is_dir() {
            saved.cwd = paths::account().home;
        }
        let typed = saved.running.as_ref().and_then(store::resume);
        Session::start(id, saved, &screen, typed)
    }

    fn new(
        id: SessionId,
        saved: Saved,
        screen: &[u8],
        pid: Option<i32>,
        master: Option<Box<dyn MasterPty + Send>>,
    ) -> (Arc<Session>, std::sync::mpsc::Receiver<Vec<u8>>) {
        let mut s = Screen::new(saved.size, true);
        s.set_info(saved.term.clone());
        s.process(screen, &mut vec![]);
        s.take_attention();
        let seen = (!saved.unread).then(|| s.fingerprint());
        let restored = saved.log_start > 0;
        let (input, input_rx) = std::sync::mpsc::channel();
        let session = Session {
            id,
            instance: random_id(),
            command: saved.command,
            pid,
            state: Mutex::new(State {
                name: saved.name,
                screen: s,
                log: Log { start: saved.log_start, ..Log::default() },
                exited: saved.exited,
                clients: HashMap::new(),
                attached: 0,
                attention: false,
                seen,
                restored_at: (restored && !saved.unread).then(Instant::now),
                active: Instant::now(),
                master,
                cwd: saved.cwd,
                unresumed: saved.running.is_some(),
                running: saved.running,
                typing: false,
                exited_at: None,
                env: saved.env,
                term: saved.term,
                on_disk: OnDisk::default(),
            }),
            changed: watch::Sender::new(()),
            input,
            backlog: Arc::default(),
            log_start: saved.log_start,
        };
        (Arc::new(session), input_rx)
    }

    /// A session whose program is gone, kept until somebody has seen the output.
    fn ended(id: SessionId, saved: Saved, screen: &[u8]) -> Result<Arc<Session>> {
        Ok(Session::new(id, saved, screen, None, None).0)
    }

    fn start(id: SessionId, saved: Saved, screen: &[u8], typed: Option<Typed>) -> Result<Arc<Session>> {
        let account = paths::account();
        let pty = native_pty_system().openpty(pty_size(saved.size)).context("opening a terminal")?;
        let mut cmd = CommandBuilder::new(&account.shell);
        cmd.arg("-l");
        cmd.cwd(&saved.cwd);
        set_env(&mut cmd, &account, &saved.name, id, &saved.env);
        let mut child = pty.slave.spawn_command(cmd).context("starting the shell")?;
        drop(pty.slave);
        let pid = child.process_id().map(|p| p as i32);
        let mut reader = pty.master.try_clone_reader()?;
        let mut writer = pty.master.take_writer()?;
        let (session, input_rx) = Session::new(id, saved, screen, pid, Some(pty.master));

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
            let mut st = s.lock();
            st.exited = Some(code);
            st.exited_at = Some(Instant::now());
            drop(st);
            s.notify();
        });

        if let Some(t) = typed {
            let s = session.clone();
            s.lock().typing = true;
            std::thread::spawn(move || s.type_at_prompt(t));
        }
        Ok(session)
    }

    /// Type once the shell looks ready, i.e. it has printed something and gone
    /// quiet. Earlier, the text would be echoed twice or lost.
    fn type_at_prompt(&self, t: Typed) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(50));
            let st = self.lock();
            if st.log.end() > self.log_start && st.active.elapsed() > Duration::from_millis(300) {
                break;
            }
        }
        self.write(format!("{}{}", t.text, if t.run { "\r" } else { "" }).into_bytes());
        self.lock().typing = false;
    }

    /// Note what is running now, for the next restart.
    pub fn observe(&self) {
        let st = self.lock();
        let (Some(pid), Some(master), None) = (self.pid, &st.master, st.exited) else { return };
        let foreground = master.process_group_leader();
        drop(st);
        let (cwd, running) = store::observe(pid, foreground);
        let mut st = self.lock();
        // It may have ended meanwhile; then keep what was seen before.
        if st.exited.is_some() {
            return;
        }
        if let Some(cwd) = cwd.and_then(|c| c.into_os_string().into_string().ok()) {
            st.cwd = cwd;
        }
        // Programs seen before the prompt belong to the shell's startup.
        if st.unresumed && (st.typing || running.is_none()) {
            return;
        }
        st.unresumed = false;
        st.running = running;
    }

    /// Write changes to disk. `last`: the daemon is about to stop.
    pub fn save(&self, last: bool) -> Result<()> {
        let mut st = self.lock();
        let settled = st.exited_at.is_none_or(|t| t.elapsed() > EXIT_SETTLES);
        if !settled && !last {
            return Ok(());
        }
        let now = Saved {
            name: st.name.clone(),
            command: self.command.clone(),
            cwd: st.cwd.clone(),
            size: st.screen.size(),
            env: st.env.clone(),
            term: st.term.clone(),
            exited: st.exited.filter(|_| settled),
            running: st.running.clone(),
            log_start: self.log_start,
            unread: st.unread(),
        };
        let new_state = st.on_disk.saved.as_ref() != Some(&now);
        let log_end = st.log.end();
        let due = last
            || (new_state && now.exited.is_some())
            || st.on_disk.at.is_none_or(|t| t.elapsed() > SAVE_SCREEN_EVERY);
        let new_output = log_end > st.on_disk.log_end.unwrap_or(self.log_start);
        let screen = (due && new_output).then(|| st.screen.history());
        drop(st);

        if let Some(data) = screen {
            store::save_screen(self.id, &data)?;
            let mut st = self.lock();
            st.on_disk.log_end = Some(log_end);
            st.on_disk.at = Some(Instant::now());
        }
        if new_state {
            store::save(self.id, &now)?;
            self.lock().on_disk.saved = Some(now);
        }
        Ok(())
    }

    pub fn alive(&self) -> bool {
        self.lock().exited.is_none()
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
        if st.restored_at.is_some_and(|t| t.elapsed() < RESTORE_SETTLES) {
            st.mark_read();
        }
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
        let foreground = self.lock().master.as_ref().and_then(|m| m.process_group_leader());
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
            cwd: st.cwd.clone(),
            idle_secs: st.active.elapsed().as_secs(),
            attached: st.attached,
            attention: st.attention,
            exited: st.exited,
            unread: st.unread(),
        }
    }
}

impl State {
    pub fn resize(&mut self, size: Size) {
        let size = size.clamped();
        if size != self.screen.size() {
            self.screen.resize(size);
            if let Some(m) = &self.master {
                let _ = m.resize(pty_size(size));
            }
        }
    }

    /// Whether there is something on the screen that no client has shown.
    pub fn unread(&self) -> bool {
        self.attached == 0 && self.seen != Some(self.screen.fingerprint())
    }

    pub fn mark_read(&mut self) {
        self.seen = Some(self.screen.fingerprint());
    }

    pub fn seen(&mut self, term: TermInfo) {
        self.attention = false;
        self.mark_read();
        self.term = term.clone().sanitized();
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
        // The user has taken over, so an offered command is dealt with.
        self.unresumed &= self.typing;
        Ok(data[known..].to_vec())
    }
}

fn pty_size(s: Size) -> PtySize {
    PtySize { rows: s.rows, cols: s.cols, pixel_width: 0, pixel_height: 0 }
}

/// The full path of a directory as the user wrote it.
pub fn expand_dir(dir: &str, home: &str) -> Result<String> {
    let dir = dir.trim();
    Ok(match dir {
        "" | "~" => home.to_owned(),
        _ => match dir.strip_prefix("~/") {
            Some(rest) => format!("{home}/{rest}"),
            None if dir.starts_with('/') => dir.to_owned(),
            // Another user's home, as a shell would read it. Not a name to create.
            None if dir.starts_with('~') => bail!("only your own home can be written as ~"),
            None => format!("{home}/{dir}"),
        },
    })
}

/// The full path of the directory to start in, which is created if missing.
fn ensure_dir(dir: &str, home: &str) -> Result<String> {
    let path = expand_dir(dir, home)?;
    std::fs::create_dir_all(&path)
        .with_context(|| format!("cannot create directory {}", clean(&path, 200)))?;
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
        if tether::CLIENT_ENV.contains(&k.as_str()) && v.len() < 200 && !v.contains('\0') {
            cmd.env(k, v);
        }
    }
    cmd.env("TERM", "xterm-256color");
    cmd.env("TETHER_SESSION", format!("{id:016x}"));
    cmd.env("TETHER_SESSION_NAME", name);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_directories_are_created() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_str().unwrap();
        for (dir, want) in [("", ""), ("~", ""), ("~/a/b", "/a/b"), ("c/d", "/c/d"), ("~/a/b", "/a/b")] {
            let path = ensure_dir(dir, home).unwrap();
            assert_eq!(path, format!("{home}{want}"));
            assert!(std::path::Path::new(&path).is_dir());
        }
        assert!(ensure_dir("~other/x", home).is_err());
        std::fs::write(tmp.path().join("file"), "").unwrap();
        assert!(ensure_dir("file", home).is_err());
        assert!(ensure_dir("file/x", home).is_err());
    }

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
