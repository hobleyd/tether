//! The client side of one attached session: passes bytes between the user's
//! terminal and the daemon, and rides out connection loss.

use crate::proto::*;
use crate::screen::{RESET, Screen, Size, TermInfo, clean};
use crate::term::{self, Input};
use crate::transport::{Conn, Target};
use anyhow::{Result, anyhow};
use std::collections::VecDeque;
use std::io::Write;
use std::time::{Duration, SystemTime};
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use unicode_width::UnicodeWidthChar;

/// Without any message for this long, the connection is considered dead.
const DEAD_AFTER: Duration = Duration::from_secs(10);
/// Tell the user about silence earlier than that.
const SILENT_AFTER: Duration = Duration::from_secs(5);
const PING_EVERY: u32 = 2;
/// Short drops heal without a visible notice.
const NOTICE_AFTER: Duration = Duration::from_millis(800);
const MAX_QUEUED: usize = 1024 * 1024;

pub enum Outcome {
    Detached,
    Ended,
    /// The terminal went away or we were told to stop.
    Quit,
}

enum Bar {
    None,
    /// Shown while disconnected.
    Lost,
    Menu,
    Rename(String),
    /// Stays until a key is pressed.
    Message(String),
}

struct Session<'a> {
    target: &'a Target,
    id: SessionId,
    name: String,
    client: u64,
    term: TermInfo,
    clear_scrollback: bool,
    screen: Screen,

    conn: Option<Conn>,
    attached: bool,
    ever_attached: bool,
    /// The program had finished before we (re)connected.
    already_ended: bool,
    /// Which incarnation of the session our input was meant for.
    instance: Option<u64>,
    /// To show once the screen has been redrawn.
    notice: Option<&'static str>,
    last_heard: Instant,
    lost_at: Option<Instant>,
    failures: u32,
    error: String,

    /// Output received so far; what a reconnect resumes from.
    offset: Option<u64>,
    acked: u64,
    snapshot: Vec<u8>,
    /// Input the daemon has not confirmed; `base` is the position of its start.
    pending: VecDeque<u8>,
    base: u64,

    bar: Bar,
    /// Output withheld from the terminal while a prompt is open.
    held: Vec<u8>,
    shown_title: String,
    ended: Option<i32>,
}

pub async fn run(
    target: &Target,
    id: SessionId,
    // Updated if the session is renamed meanwhile.
    name: &mut String,
    term: &TermInfo,
    clear_scrollback: bool,
) -> Result<Outcome> {
    if std::env::var("TETHER_SESSION").is_ok_and(|s| s == format!("{id:016x}")) {
        return Err(anyhow!("you are already inside this session"));
    }
    let now = Instant::now();
    let mut s = Session {
        target,
        id,
        name: name.clone(),
        client: random_id(),
        term: term.clone(),
        clear_scrollback,
        screen: Screen::new(term::current_size(), false),
        conn: None,
        attached: false,
        ever_attached: false,
        already_ended: false,
        instance: None,
        notice: None,
        last_heard: now,
        lost_at: None,
        failures: 0,
        error: String::new(),
        offset: None,
        acked: 0,
        snapshot: vec![],
        pending: VecDeque::new(),
        base: 0,
        bar: Bar::None,
        held: vec![],
        shown_title: String::new(),
        ended: None,
    };
    let result = s.run().await;
    name.clone_from(&s.name);
    // Undo whatever modes the program set, and leave a clean line.
    let mut out = RESET.to_vec();
    let _ = write!(out, "\x1b]2;\x1b\\\x1b[{};1H\r\n", s.screen.size().rows);
    let _ = term::write(&out);
    result
}

impl Session<'_> {
    async fn run(&mut self) -> Result<Outcome> {
        let mut input = Input::start()?;
        let mut winch = signal(SignalKind::window_change())?;
        let mut stop = signal(SignalKind::terminate())?;
        let mut hup = signal(SignalKind::hangup())?;
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut ticks = 0u32;
        let mut clock = SystemTime::now();
        let mut attempt = Some(self.dial());

        loop {
            tokio::select! {
                data = input.rx.recv() => {
                    let Some(data) = data else { return Ok(Outcome::Quit) };
                    if let Some(outcome) = self.typed(&data).await? {
                        return Ok(outcome);
                    }
                }
                msg = async { self.conn.as_mut().unwrap().link.rx.recv().await }, if self.conn.is_some() => {
                    match msg {
                        Some(m) => {
                            self.heard()?;
                            if !self.received(m)? {
                                self.lose("connection got out of step");
                            }
                        }
                        None => self.lose("connection closed"),
                    }
                }
                conn = async { attempt.as_mut().unwrap().await }, if attempt.is_some() => {
                    attempt = None;
                    match conn? {
                        Ok(c) => self.connected(c)?,
                        Err(e) if !self.ever_attached => return Err(e),
                        Err(e) => {
                            self.failures += 1;
                            self.error = clean(&format!("{e:#}"), 200);
                        }
                    }
                }
                _ = winch.recv() => self.resized()?,
                _ = stop.recv() => return Ok(Outcome::Quit),
                _ = hup.recv() => return Ok(Outcome::Quit),
                _ = tick.tick() => {
                    ticks += 1;
                    // The monotonic clock stops while a laptop sleeps. After a
                    // jump, assume the connection did not survive.
                    let gap = clock.elapsed().unwrap_or_default();
                    clock = SystemTime::now();
                    if gap > Duration::from_secs(8) {
                        self.lose("this computer was asleep");
                        self.failures = 0;
                        if let Some(a) = attempt.take() {
                            a.abort();
                        }
                    }
                    if self.conn.is_some() {
                        if self.last_heard.elapsed() > DEAD_AFTER {
                            self.lose("no response");
                        } else if ticks.is_multiple_of(PING_EVERY) {
                            self.send(Request::Ping);
                        }
                        if self.last_heard.elapsed() > SILENT_AFTER && self.lost_at.is_none() {
                            self.lost_at = Some(self.last_heard);
                            self.error = "no response".into();
                        }
                    }
                    self.ack(true);
                }
            }

            if self.ended.is_some() && matches!(self.bar, Bar::None) {
                self.finish(Some(Request::Kill { id: self.id })).await;
                return Ok(Outcome::Ended);
            }
            if self.conn.is_none() && attempt.is_none() && self.ended.is_none() {
                attempt = Some(self.dial());
            }
            self.show_loss()?;
        }
    }

    /// Start connecting, waiting longer after repeated failures.
    fn dial(&self) -> JoinHandle<Result<Conn>> {
        let target = self.target.clone();
        let wait = match self.failures {
            0 => 0,
            n => (250u64 << n.min(5)).min(5000),
        };
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(wait)).await;
            target.connect().await
        })
    }

    fn send(&mut self, r: Request) {
        // A failure here also ends the receiving side, which is handled there.
        if let Some(c) = &self.conn {
            let _ = c.link.tx.send(r);
        }
    }

    fn connected(&mut self, c: Conn) -> Result<()> {
        self.conn = Some(c);
        self.last_heard = Instant::now();
        self.snapshot.clear();
        self.send(Request::Attach(Attach {
            id: self.id,
            client: self.client,
            size: term::current_size(),
            term: self.term.clone(),
            resume: self.offset,
            input_base: self.base,
        }));
        Ok(())
    }

    fn lose(&mut self, why: &str) {
        if self.conn.take().is_some() && self.lost_at.is_none() {
            self.lost_at = Some(Instant::now());
            self.error = why.to_owned();
        }
        self.attached = false;
    }

    fn heard(&mut self) -> Result<()> {
        self.last_heard = Instant::now();
        // A slow link came back by itself.
        if self.attached && self.lost_at.take().is_some() && matches!(self.bar, Bar::Lost) {
            self.close_bar()?;
        }
        Ok(())
    }

    fn show_loss(&mut self) -> Result<()> {
        let Some(at) = self.lost_at else { return Ok(()) };
        if at.elapsed() < NOTICE_AFTER || !matches!(self.bar, Bar::None | Bar::Lost) {
            return Ok(());
        }
        self.bar = Bar::Lost;
        self.draw_bar()
    }

    /// Handle one message. False means the stream is inconsistent.
    fn received(&mut self, m: Reply) -> Result<bool> {
        match m {
            Reply::Instance(new) => {
                // Restored after a restart. What was typed for the old programs
                // must not reach the new ones, least of all a shell.
                if self.instance.replace(new).is_some_and(|old| old != new) && !self.pending.is_empty() {
                    self.pending.clear();
                    self.notice = Some("the server restarted; what you typed meanwhile was not sent");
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
                self.already_ended = ended;
                self.lost_at = None;
                self.failures = 0;
                self.name = name;
                self.acked = self.offset.unwrap_or(0);
                if matches!(self.bar, Bar::Lost) {
                    self.close_bar()?;
                }
                // Deliver what was typed while disconnected.
                let queued: Vec<u8> = self.pending.iter().copied().collect();
                for (i, part) in queued.chunks(CHUNK).enumerate() {
                    let offset = self.base + (i * CHUNK) as u64;
                    self.send(Request::Input { offset, data: part.to_vec() });
                }
                self.update_title()?;
            }
            Reply::Snapshot { offset, data, done } => {
                self.snapshot.extend_from_slice(&data);
                if done {
                    self.close_bar()?;
                    self.screen = Screen::new(term::current_size(), false);
                    self.shown_title.clear();
                    let mut out = RESET.to_vec();
                    out.extend_from_slice(b"\x1b[H\x1b[2J");
                    if self.clear_scrollback {
                        out.extend_from_slice(b"\x1b[3J");
                    }
                    term::write(&out)?;
                    let data = std::mem::take(&mut self.snapshot);
                    self.show(&data)?;
                    self.offset = Some(offset);
                    self.acked = offset;
                    if let Some(n) = self.notice.take() {
                        self.open_bar(Bar::Message(n.into()))?;
                    }
                }
            }
            Reply::Output { offset, data } => {
                if self.offset != Some(offset) {
                    return Ok(false);
                }
                self.offset = Some(offset + data.len() as u64);
                if matches!(self.bar, Bar::None) {
                    self.show(&data)?;
                    self.ack(false);
                } else {
                    self.held.extend_from_slice(&data);
                }
            }
            Reply::InputAck { offset } => {
                let n = offset.saturating_sub(self.base).min(self.pending.len() as u64);
                self.pending.drain(..n as usize);
                self.base += n;
            }
            Reply::Renamed(name) => {
                self.name = name;
                self.update_title()?;
            }
            Reply::Exited(code) => {
                self.ended = Some(code);
                // Nobody saw it end, so give the user time to read the output.
                if self.already_ended {
                    self.close_bar()?;
                    self.open_bar(Bar::Message(format!("session ended (exit code {code})")))?;
                }
            }
            Reply::Error(e) if self.attached => {
                self.close_bar()?;
                self.open_bar(Bar::Message(clean(&e, 200)))?;
            }
            Reply::Error(e) => return Err(anyhow!(clean(&e, 200))),
            _ => {}
        }
        Ok(true)
    }

    fn show(&mut self, data: &[u8]) -> Result<()> {
        let mut out = Vec::with_capacity(data.len());
        self.screen.process(data, &mut out);
        // The daemon answers queries; this side only follows along.
        self.screen.take_replies();
        term::write(&out)?;
        self.update_title()
    }

    fn update_title(&mut self) -> Result<()> {
        let mut t = clean(&self.name, 64);
        if !matches!(self.target, Target::Local) {
            t = format!("{t} @ {}", self.target.name());
        }
        if !self.screen.title().is_empty() {
            t = format!("{t} — {}", self.screen.title());
        }
        if t != self.shown_title {
            term::write(format!("\x1b]2;{t}\x1b\\").as_bytes())?;
            self.shown_title = t;
        }
        Ok(())
    }

    /// Tell the daemon how far we got, in batches unless `now`.
    fn ack(&mut self, now: bool) {
        let Some(offset) = self.offset else { return };
        let due = offset - self.acked;
        if self.attached && self.held.is_empty() && due > 0 && (now || due >= WINDOW / 8) {
            self.acked = offset;
            self.send(Request::OutputAck { offset });
        }
    }

    fn resized(&mut self) -> Result<()> {
        let size = term::current_size();
        self.screen.resize(size);
        if self.attached {
            self.send(Request::Resize(size));
        }
        if !matches!(self.bar, Bar::None) {
            self.draw_bar()?;
        }
        Ok(())
    }

    async fn typed(&mut self, data: &[u8]) -> Result<Option<Outcome>> {
        if matches!(self.bar, Bar::None | Bar::Lost) {
            let Some((start, end)) = find_prefix(data) else {
                self.enqueue(data);
                return Ok(None);
            };
            self.enqueue(&data[..start]);
            self.open_bar(Bar::Menu)?;
            let rest = &data[end..];
            return if rest.is_empty() { Ok(None) } else { Box::pin(self.typed(rest)).await };
        }

        let keys = plain_keys(data);
        for (i, &key) in keys.iter().enumerate() {
            match &mut self.bar {
                Bar::Menu => match key {
                    'd' | 'q' => {
                        self.close_bar()?;
                        self.finish(Some(Request::Detach)).await;
                        return Ok(Some(Outcome::Detached));
                    }
                    'r' => {
                        let name = self.name.clone();
                        self.bar = Bar::Rename(name);
                        self.draw_bar()?;
                    }
                    '\x1c' | '\\' => {
                        self.close_bar()?;
                        self.enqueue(b"\x1c");
                    }
                    _ => self.close_bar()?,
                },
                Bar::Rename(name) => match key {
                    '\r' | '\n' => {
                        let name = std::mem::take(name);
                        self.close_bar()?;
                        if name.trim() == self.name {
                        } else if self.attached {
                            self.send(Request::Rename { id: self.id, name });
                        } else {
                            let msg = "cannot rename while disconnected".to_owned();
                            self.open_bar(Bar::Message(msg))?;
                        }
                    }
                    '\x1b' | '\x03' => self.close_bar()?,
                    '\x7f' | '\x08' => {
                        name.pop();
                        self.draw_bar()?;
                    }
                    '\x15' => {
                        name.clear();
                        self.draw_bar()?;
                    }
                    c if !c.is_control() && name.chars().count() < 64 => {
                        name.push(c);
                        self.draw_bar()?;
                    }
                    _ => {}
                },
                Bar::Message(_) => self.close_bar()?,
                Bar::None | Bar::Lost => {
                    // The bar closed part-way; the rest is ordinary input.
                    let rest: String = keys[i..].iter().collect();
                    self.enqueue(rest.as_bytes());
                    break;
                }
            }
        }
        Ok(None)
    }

    fn enqueue(&mut self, data: &[u8]) {
        if data.is_empty() || self.ended.is_some() {
            return;
        }
        if self.pending.len() + data.len() > MAX_QUEUED {
            let _ = term::write(b"\x07");
            return;
        }
        let offset = self.base + self.pending.len() as u64;
        self.pending.extend(data);
        if self.attached {
            for (i, part) in data.chunks(CHUNK).enumerate() {
                self.send(Request::Input { offset: offset + (i * CHUNK) as u64, data: part.to_vec() });
            }
        }
    }

    /// Before leaving, give typed input and a last request time to arrive.
    async fn finish(&mut self, last: Option<Request>) {
        if !self.attached {
            return;
        }
        let kill = matches!(last, Some(Request::Kill { .. }));
        let deadline = Instant::now() + Duration::from_millis(1500);
        if kill {
            self.send(Request::Kill { id: self.id });
        }
        let mut waiting = kill || !self.pending.is_empty();
        while waiting {
            let Some(c) = self.conn.as_mut() else { break };
            match tokio::time::timeout_at(deadline, c.link.rx.recv()).await {
                Ok(Some(Reply::InputAck { offset })) if !kill => {
                    waiting = offset < self.base + self.pending.len() as u64;
                }
                Ok(Some(Reply::Ok)) if kill => waiting = false,
                Ok(Some(_)) => {}
                _ => break,
            }
        }
        self.send(Request::Detach);
    }

    fn open_bar(&mut self, bar: Bar) -> Result<()> {
        self.bar = bar;
        // Get plain key codes for the prompt whatever the program asked for.
        term::write(b"\x1b[>0u")?;
        self.draw_bar()
    }

    fn close_bar(&mut self) -> Result<()> {
        let old = std::mem::replace(&mut self.bar, Bar::None);
        if matches!(old, Bar::None) {
            return Ok(());
        }
        let mut out = vec![];
        if !matches!(old, Bar::Lost) {
            out.extend_from_slice(b"\x1b[<1u");
        }
        self.screen.begin_overlay(&mut out);
        self.screen.repaint_row(self.screen.size().rows - 1, &mut out);
        term::write(&out)?;
        let held = std::mem::take(&mut self.held);
        if !held.is_empty() {
            self.show(&held)?;
        }
        self.ack(false);
        Ok(())
    }

    fn draw_bar(&mut self) -> Result<()> {
        let mut prompt = false;
        let text = match &self.bar {
            Bar::None => return Ok(()),
            Bar::Menu => {
                format!(" {} │ d detach · r rename · \\ send Ctrl-\\ · esc cancel", clean(&self.name, 64))
            }
            Bar::Rename(n) => {
                prompt = true;
                format!(" rename session: {n}")
            }
            Bar::Message(m) => format!(" {m} — press any key"),
            Bar::Lost => {
                let secs = self.lost_at.map_or(0, |t| t.elapsed().as_secs());
                let queued = match self.pending.len() {
                    0 => String::new(),
                    n => format!(" · {n} bytes typed will be sent"),
                };
                format!(
                    " reconnecting to {} ({secs}s){queued} · Ctrl-\\ d to leave · {}",
                    self.target.name(),
                    self.error
                )
            }
        };
        let Size { cols, rows } = self.screen.size();
        let (text, width) = fit(&text, cols as usize - 1);
        let colour = if matches!(self.bar, Bar::Lost) { "30;43" } else { "30;46" };
        let mut out = vec![];
        self.screen.begin_overlay(&mut out);
        let pad = " ".repeat(cols as usize - width);
        let _ = write!(out, "\x1b[{rows};1H\x1b[{colour}m{text}{pad}\x1b[0m");
        if prompt {
            let _ = write!(out, "\x1b[{rows};{}H\x1b[?25h", width + 1);
        } else {
            self.screen.end_overlay(&mut out);
        }
        term::write(&out)?;
        Ok(())
    }
}

/// Cut `s` to at most `max` columns; returns its width too.
fn fit(s: &str, max: usize) -> (String, usize) {
    let mut width = 0;
    let mut out = String::new();
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if width + w > max {
            break;
        }
        width += w;
        out.push(c);
    }
    (out, width)
}

/// Find Ctrl-\ however the terminal currently encodes it.
fn find_prefix(data: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i < data.len() {
        if data[i] == 0x1c {
            return Some((i, i + 1));
        }
        if data[i..].starts_with(b"\x1b[") {
            let body = &data[i + 2..];
            let len = body.iter().position(|b| (0x40..0x7f).contains(b))?;
            if is_ctrl_backslash(&body[..len], body[len]) {
                return Some((i, i + 2 + len + 1));
            }
            i += 2 + len;
        }
        i += 1;
    }
    None
}

fn is_ctrl_backslash(params: &[u8], last: u8) -> bool {
    let Ok(p) = std::str::from_utf8(params) else { return false };
    let mut f = p.split(';');
    let (key, mods) = match last {
        // Kitty: 92[:alternates];modifiers[:event]u
        b'u' => (f.next().and_then(|k| k.split(':').next()), f.next().unwrap_or("1")),
        // xterm modifyOtherKeys: 27;modifiers;92~
        b'~' if f.next() == Some("27") => {
            let m = f.next().unwrap_or("1");
            (f.next(), m)
        }
        _ => return false,
    };
    let mut m = mods.split(':');
    let mods: u32 = m.next().and_then(|m| m.parse().ok()).unwrap_or(1);
    let released = m.next() == Some("3");
    // Ignore caps lock (64) and num lock (128).
    key == Some("92") && !released && mods.wrapping_sub(1) & !(64 | 128) == 4
}

/// Characters typed into a prompt, without cursor keys, mouse reports and such.
fn plain_keys(data: &[u8]) -> Vec<char> {
    let text = String::from_utf8_lossy(data);
    let mut out = vec![];
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        match (c, it.peek()) {
            ('\x1b', Some('[')) => {
                it.next();
                for c in it.by_ref() {
                    if ('\x40'..='\x7e').contains(&c) {
                        break;
                    }
                }
            }
            ('\x1b', Some('O')) => {
                it.next();
                it.next();
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_the_prefix_in_every_encoding() {
        assert_eq!(find_prefix(b"ab\x1cd"), Some((2, 3)));
        assert_eq!(find_prefix(b"\x1b[92;5u"), Some((0, 7)));
        assert_eq!(find_prefix(b"\x1b[A\x1b[92;69:1u"), Some((3, 13)));
        assert_eq!(find_prefix(b"\x1b[27;5;92~"), Some((0, 10)));
        assert_eq!(find_prefix(b"\x1b[92;5:3u"), None);
        assert_eq!(find_prefix(b"\x1b[92u\x1b[97;5u\x1b[<0;1;1M\\"), None);
    }

    #[test]
    fn prompts_ignore_special_keys() {
        assert_eq!(plain_keys("a\x1b[A\x1bOBé\r".as_bytes()), ['a', 'é', '\r']);
        assert_eq!(plain_keys(b"\x1b"), ['\x1b']);
    }
}
