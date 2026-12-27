//! One attached session. Keeps a screen up to date for the UI to draw, and
//! rides out lost connections and the app being suspended.

use crate::ssh::Conn;
use anyhow::{Result, bail};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tether_core::proto::*;
use tether_core::screen::{Screen, Size, TermInfo, clean};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// Without any message for this long, the connection is considered dead.
const DEAD_AFTER: Duration = Duration::from_secs(10);
const PING_EVERY: Duration = Duration::from_secs(2);
/// After the app was suspended the connection has usually gone, so find out fast.
const WAKE_LIMIT: Duration = Duration::from_secs(3);
const MAX_QUEUED: usize = 1024 * 1024;

pub type Dial = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<Conn>> + Send>> + Send + Sync>;
/// Called, from any thread, when there is something new to draw.
pub type Changed = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone, PartialEq, Debug)]
pub enum Status {
    Connecting,
    Live,
    /// Retrying. Typing still works and is delivered later.
    Lost {
        since: Instant,
        error: String,
    },
    /// `before`: it had already finished when we attached.
    Ended {
        code: i32,
        before: bool,
    },
    /// It could not be attached to at all.
    Failed(String),
}

pub struct View {
    pub screen: Screen,
    pub name: String,
    pub status: Status,
    /// Bytes typed that the server has not confirmed.
    pub unsent: usize,
    /// Text a program put on the clipboard, for the UI to take.
    pub clipboard: Option<String>,
    /// An answer to show once, such as a refused rename.
    pub notice: Option<String>,
}

enum Cmd {
    Input(Vec<u8>),
    Resize(Size),
    Rename(String),
    Wake,
    Leave,
}

pub struct Client {
    view: Arc<Mutex<View>>,
    tx: mpsc::UnboundedSender<Cmd>,
}

impl Client {
    pub fn start(
        rt: &Handle,
        dial: Dial,
        id: SessionId,
        name: String,
        size: Size,
        term: TermInfo,
        changed: Changed,
    ) -> Client {
        let view = Arc::new(Mutex::new(View {
            screen: Screen::new(size, false),
            name,
            status: Status::Connecting,
            unsent: 0,
            clipboard: None,
            notice: None,
        }));
        let (tx, rx) = mpsc::unbounded_channel();
        let engine = Engine {
            dial,
            id,
            client: random_id(),
            size,
            term,
            changed,
            view: view.clone(),
            conn: None,
            attached: false,
            ever_attached: false,
            ended_before: false,
            instance: None,
            last_heard: Instant::now(),
            must_answer_by: None,
            failures: 0,
            offset: None,
            acked: 0,
            snapshot: vec![],
            pending: VecDeque::new(),
            base: 0,
        };
        rt.spawn(engine.run(rx));
        Client { view, tx }
    }

    pub fn view(&self) -> MutexGuard<'_, View> {
        self.view.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn input(&self, data: Vec<u8>) {
        if !data.is_empty() {
            let _ = self.tx.send(Cmd::Input(data));
        }
    }
    pub fn resize(&self, size: Size) {
        let _ = self.tx.send(Cmd::Resize(size));
    }
    pub fn rename(&self, name: String) {
        let _ = self.tx.send(Cmd::Rename(name));
    }
    /// The app is on screen again.
    pub fn wake(&self) {
        let _ = self.tx.send(Cmd::Wake);
    }
}

impl Drop for Client {
    /// Leaves the session running. What was typed is still delivered.
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Leave);
    }
}

struct Engine {
    dial: Dial,
    id: SessionId,
    client: u64,
    size: Size,
    term: TermInfo,
    changed: Changed,
    view: Arc<Mutex<View>>,

    conn: Option<Conn>,
    attached: bool,
    ever_attached: bool,
    ended_before: bool,
    /// Which incarnation of the session our input was meant for.
    instance: Option<u64>,
    last_heard: Instant,
    must_answer_by: Option<Instant>,
    failures: u32,

    /// Output received so far; what a reconnect resumes from.
    offset: Option<u64>,
    acked: u64,
    snapshot: Vec<u8>,
    /// Input the daemon has not confirmed; `base` is the position of its start.
    pending: VecDeque<u8>,
    base: u64,
}

impl Engine {
    fn update(&self, f: impl FnOnce(&mut View)) {
        f(&mut self.view.lock().unwrap_or_else(|e| e.into_inner()));
        (self.changed)();
    }

    fn ended(&self) -> bool {
        matches!(self.view.lock().unwrap().status, Status::Ended { .. })
    }

    async fn run(mut self, mut cmds: mpsc::UnboundedReceiver<Cmd>) {
        let mut tick = tokio::time::interval(PING_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut attempt = Some(self.dial());
        loop {
            let deadline = self.must_answer_by.unwrap_or(self.last_heard + DEAD_AFTER);
            tokio::select! {
                cmd = cmds.recv() => match cmd {
                    Some(Cmd::Input(data)) => self.enqueue(&data),
                    Some(Cmd::Resize(size)) => {
                        self.size = size;
                        self.update(|v| v.screen.resize(size));
                        self.send(Request::Resize(size));
                    }
                    Some(Cmd::Rename(name)) if self.attached => self.send(Request::Rename { id: self.id, name }),
                    Some(Cmd::Rename(_)) => {
                        self.update(|v| v.notice = Some("Cannot rename while disconnected.".into()));
                    }
                    Some(Cmd::Wake) => {
                        self.failures = 0;
                        if self.conn.is_some() {
                            self.must_answer_by = Some(Instant::now() + WAKE_LIMIT);
                            self.send(Request::Ping);
                        } else if let Some(a) = attempt.take() {
                            // It may be waiting, or stuck on a network that is gone.
                            a.abort();
                            attempt = Some(self.dial());
                        }
                    }
                    Some(Cmd::Leave) | None => {
                        if let Some(a) = attempt { a.abort() }
                        return self.leave().await;
                    }
                },
                msg = async { self.conn.as_mut().unwrap().link.rx.recv().await }, if self.conn.is_some() => {
                    self.last_heard = Instant::now();
                    self.must_answer_by = None;
                    match msg.map(|m| self.received(m)) {
                        Some(Ok(true)) => {}
                        Some(Ok(false)) => self.lose("connection got out of step"),
                        Some(Err(e)) => {
                            self.update(|v| v.status = Status::Failed(format!("{e:#}")));
                            return;
                        }
                        None => self.lose("connection closed"),
                    }
                }
                conn = async { attempt.as_mut().unwrap().await }, if attempt.is_some() => {
                    attempt = None;
                    match conn.unwrap_or_else(|e| Err(e.into())) {
                        Ok(c) => self.connected(c),
                        Err(e) if !self.ever_attached => {
                            self.update(|v| v.status = Status::Failed(format!("{e:#}")));
                            return;
                        }
                        Err(e) => {
                            self.failures += 1;
                            self.lost(&clean(&format!("{e:#}"), 200));
                        }
                    }
                }
                _ = tokio::time::sleep_until(deadline), if self.conn.is_some() => self.lose("no response"),
                _ = tick.tick() => {
                    self.send(Request::Ping);
                    self.ack(true);
                }
            }
            if self.conn.is_none() && attempt.is_none() && !self.ended() {
                attempt = Some(self.dial());
            }
        }
    }

    /// Start connecting, waiting longer after repeated failures.
    fn dial(&self) -> JoinHandle<Result<Conn>> {
        let dial = self.dial.clone();
        let wait = match self.failures {
            0 => 0,
            n => (250u64 << n.min(5)).min(5000),
        };
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(wait)).await;
            dial().await
        })
    }

    fn send(&self, r: Request) {
        // A failure here also ends the receiving side, which is handled there.
        if let Some(c) = &self.conn {
            let _ = c.link.tx.send(r);
        }
    }

    fn connected(&mut self, c: Conn) {
        self.conn = Some(c);
        self.last_heard = Instant::now();
        self.must_answer_by = None;
        self.snapshot.clear();
        self.send(Request::Attach(Attach {
            id: self.id,
            client: self.client,
            size: self.size,
            term: self.term.clone(),
            resume: self.offset,
            input_base: self.base,
        }));
    }

    fn lose(&mut self, why: &str) {
        self.conn = None;
        self.attached = false;
        self.must_answer_by = None;
        if !self.ended() {
            self.lost(why);
        }
    }

    fn lost(&self, why: &str) {
        self.update(|v| {
            let since = match v.status {
                Status::Lost { since, .. } => since,
                _ => Instant::now(),
            };
            v.status = Status::Lost { since, error: why.to_owned() };
        });
    }

    /// Handle one message. False means the stream is inconsistent.
    fn received(&mut self, m: Reply) -> Result<bool> {
        match m {
            Reply::Instance(new) => {
                // Restored after a restart. What was typed for the old programs
                // must not reach the new ones, least of all a shell.
                if self.instance.replace(new).is_some_and(|old| old != new) && !self.pending.is_empty() {
                    self.pending.clear();
                    let text = "The server restarted. What you typed meanwhile was not sent.";
                    self.update(|v| v.notice = Some(text.into()));
                }
            }
            Reply::Attached { name, input_offset, ended } => {
                let Some(known) = input_offset.checked_sub(self.base) else { return Ok(false) };
                if known > self.pending.len() as u64 {
                    return Ok(false);
                }
                self.pending.drain(..known as usize);
                self.base = input_offset;
                self.attached = true;
                self.ever_attached = true;
                self.ended_before = ended;
                self.failures = 0;
                self.acked = self.offset.unwrap_or(0);
                // Deliver what was typed while disconnected.
                let queued: Vec<u8> = self.pending.iter().copied().collect();
                self.transmit(self.base, &queued);
                let unsent = self.pending.len();
                self.update(|v| {
                    v.name = name;
                    v.status = Status::Live;
                    v.unsent = unsent;
                });
            }
            Reply::Snapshot { offset, data, done } => {
                self.snapshot.extend_from_slice(&data);
                if done {
                    let data = std::mem::take(&mut self.snapshot);
                    let mut screen = Screen::new(self.size, false);
                    screen.process(&data, &mut vec![]);
                    screen.take_replies();
                    self.update(|v| v.screen = screen);
                    self.offset = Some(offset);
                    self.acked = offset;
                }
            }
            Reply::Output { offset, data } => {
                if self.offset != Some(offset) {
                    return Ok(false);
                }
                self.offset = Some(offset + data.len() as u64);
                self.update(|v| {
                    let mut passed = vec![];
                    v.screen.process(&data, &mut passed);
                    // The daemon answers queries; this side only follows along.
                    v.screen.take_replies();
                    if let Some(text) = v.screen.take_clipboard() {
                        v.clipboard = Some(text);
                    }
                });
                self.ack(false);
            }
            Reply::InputAck { offset } => {
                let n = offset.saturating_sub(self.base).min(self.pending.len() as u64);
                self.pending.drain(..n as usize);
                self.base += n;
                self.view.lock().unwrap().unsent = self.pending.len();
            }
            Reply::Renamed(name) => self.update(|v| v.name = name),
            Reply::Exited(code) => {
                let before = self.ended_before;
                self.update(|v| v.status = Status::Ended { code, before });
            }
            Reply::Error(e) if self.attached => self.update(|v| v.notice = Some(clean(&e, 200))),
            Reply::Error(e) => bail!(clean(&e, 200)),
            _ => {}
        }
        Ok(true)
    }

    /// Tell the daemon how far we got, in batches unless `now`.
    fn ack(&mut self, now: bool) {
        let Some(offset) = self.offset else { return };
        let due = offset - self.acked;
        if self.attached && due > 0 && (now || due >= WINDOW / 8) {
            self.acked = offset;
            self.send(Request::OutputAck { offset });
        }
    }

    fn enqueue(&mut self, data: &[u8]) {
        if self.ended() {
            return;
        }
        if self.pending.len() + data.len() > MAX_QUEUED {
            return self.update(|v| v.notice = Some("Too much is waiting to be sent.".into()));
        }
        let offset = self.base + self.pending.len() as u64;
        self.pending.extend(data);
        if self.attached {
            self.transmit(offset, data);
        }
        let unsent = self.pending.len();
        self.view.lock().unwrap().unsent = unsent;
        if !self.attached {
            (self.changed)();
        }
    }

    fn transmit(&self, offset: u64, data: &[u8]) {
        for (i, part) in data.chunks(CHUNK).enumerate() {
            self.send(Request::Input { offset: offset + (i * CHUNK) as u64, data: part.to_vec() });
        }
    }

    /// Give typed input time to arrive, and forget a session that has ended.
    async fn leave(mut self) {
        let ended = self.ended();
        if !self.attached {
            return;
        }
        if ended {
            self.send(Request::Kill { id: self.id });
        }
        let deadline = Instant::now() + Duration::from_millis(1500);
        let target = self.base + self.pending.len() as u64;
        let mut waiting = ended || !self.pending.is_empty();
        while waiting {
            let Some(c) = self.conn.as_mut() else { break };
            match tokio::time::timeout_at(deadline, c.link.rx.recv()).await {
                Ok(Some(Reply::InputAck { offset })) if !ended => waiting = offset < target,
                Ok(Some(Reply::Ok)) if ended => waiting = false,
                Ok(Some(_)) => {}
                _ => break,
            }
        }
        self.send(Request::Detach);
        // Let it reach the network before the connection is dropped.
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}
