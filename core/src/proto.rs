//! Wire protocol: length-prefixed postcard messages over any byte stream.

use crate::screen::{Size, TermInfo};
use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Bump on any change to the messages below. To stay compatible, only add
/// variants, at the end, and send them only to peers that know them.
pub const VERSION: u32 = 4;
/// Oldest version still spoken. 2 added `Reply::Instance`. Since 3,
/// `Request::Shutdown` keeps the sessions for the next daemon. 4 added
/// `Reply::Listed`.
pub const MIN_VERSION: u32 = 1;
/// Printed by `tether proxy` so the client can skip login banners.
pub const MAGIC: &[u8] = b"\n\0tether-proxy\0\n";
/// Unacknowledged output allowed in flight. Keeps Ctrl-C responsive.
pub const WINDOW: u64 = 256 * 1024;
pub const CHUNK: usize = 32 * 1024;
/// The daemon drops connections silent for this long. Clients ping far more often.
pub const IDLE_LIMIT: Duration = Duration::from_secs(30);
const MAX_FRAME: usize = 8 * 1024 * 1024;

pub type SessionId = u64;

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    Hello {
        version: u32,
    },
    Ping,
    List,
    Create(NewSession),
    Rename {
        id: SessionId,
        name: String,
    },
    /// End the program (if still running) and forget the session.
    Kill {
        id: SessionId,
    },
    /// Save the sessions and stop the daemon. The connection closes when it has.
    Shutdown,
    Attach(Attach),
    /// `offset` is the position of `data` in everything this client ever typed.
    Input {
        offset: u64,
        data: Vec<u8>,
    },
    /// All output before `offset` was received.
    OutputAck {
        offset: u64,
    },
    Resize(Size),
    Detach,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct NewSession {
    pub name: String,
    pub cwd: String,
    pub command: String,
    pub env: Vec<(String, String)>,
    pub size: Size,
    pub term: TermInfo,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Attach {
    pub id: SessionId,
    /// Random, and stable across reconnects of one client.
    pub client: u64,
    pub size: Size,
    pub term: TermInfo,
    /// Output position to continue from; `None` for a fresh terminal.
    pub resume: Option<u64>,
    /// Position of the oldest input the client still holds.
    pub input_base: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Reply {
    Hello {
        version: u32,
        host: String,
    },
    Pong,
    Ok,
    Error(String),
    Sessions(Vec<SessionInfo>),
    Created(SessionInfo),
    /// Input before `input_offset` has already been delivered. `ended`: the
    /// program finished before this attach.
    Attached {
        name: String,
        input_offset: u64,
        ended: bool,
    },
    /// A terminal rebuild, in parts. Output continues at `offset`.
    Snapshot {
        offset: u64,
        data: Vec<u8>,
        done: bool,
    },
    Output {
        offset: u64,
        data: Vec<u8>,
    },
    InputAck {
        offset: u64,
    },
    Renamed(String),
    Exited(i32),
    /// Sent before `Attached`. Changes when the session is restored after a
    /// restart: its programs are new ones, so older input is not for them.
    Instance(u64),
    /// Instead of `Sessions`, since a `SessionInfo` cannot grow: also which of
    /// them are `unread`. `Conn::call` turns it into `Sessions`.
    Listed {
        sessions: Vec<SessionInfo>,
        unread: Vec<SessionId>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: SessionId,
    pub name: String,
    pub title: String,
    pub command: String,
    pub cwd: String,
    pub idle_secs: u64,
    pub attached: u32,
    pub attention: bool,
    pub exited: Option<i32>,
    /// It shows something that no client has shown yet. Travels separately, in
    /// `Reply::Listed`; always false from daemons before version 4.
    #[serde(skip)]
    pub unread: bool,
}

/// A connection with its own reader and writer tasks, so neither direction can
/// block the other and receiving is cancel-safe.
pub struct Link<Tx, Rx> {
    pub tx: mpsc::UnboundedSender<Tx>,
    pub rx: mpsc::Receiver<Rx>,
    reader: JoinHandle<()>,
}

impl<Tx, Rx> Drop for Link<Tx, Rx> {
    fn drop(&mut self) {
        // The writer stops by itself once everything queued is flushed.
        self.reader.abort();
    }
}

impl<Tx, Rx> Link<Tx, Rx>
where
    Tx: Serialize + Send + Sync + 'static,
    Rx: DeserializeOwned + Send + 'static,
{
    pub fn new<R, W>(mut r: R, mut w: W) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (tx, mut out) = mpsc::unbounded_channel::<Tx>();
        let (inc, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            while let Some(m) = out.recv().await {
                match tokio::time::timeout(IDLE_LIMIT, write_frame(&mut w, &m)).await {
                    Ok(Ok(())) => {}
                    _ => break,
                }
            }
            let _ = w.shutdown().await;
        });
        let reader = tokio::spawn(async move {
            while let Ok(m) = read_frame(&mut r).await {
                if inc.send(m).await.is_err() {
                    break;
                }
            }
        });
        Link { tx, rx, reader }
    }
}

async fn write_frame<T: Serialize>(w: &mut (impl AsyncWrite + Unpin), m: &T) -> Result<()> {
    let body = postcard::to_stdvec(m)?;
    let mut frame = Vec::with_capacity(body.len() + 4);
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(&body);
    w.write_all(&frame).await?;
    w.flush().await?;
    Ok(())
}

async fn read_frame<T: DeserializeOwned>(r: &mut (impl AsyncRead + Unpin)) -> Result<T> {
    let mut len = [0; 4];
    r.read_exact(&mut len).await?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        bail!("frame of {len} bytes is too large");
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body).await?;
    Ok(postcard::from_bytes(&body)?)
}

pub enum Greeting {
    Ready {
        host: String,
    },
    /// The daemon speaks only this version: connect again and offer it.
    Older(u32),
}

/// A connection to a daemon that has answered.
pub struct Conn {
    pub link: Link<Request, Reply>,
    pub host: String,
    /// The protocol version spoken.
    pub version: u32,
    /// What the connection runs over, such as an ssh process. It ends when
    /// this is dropped.
    _over: Box<dyn Send>,
}

impl Conn {
    pub fn new(link: Link<Request, Reply>, host: String, version: u32, over: impl Send + 'static) -> Conn {
        Conn { link, host, version, _over: Box::new(over) }
    }

    /// Send one request and wait for its reply. Not for attached connections.
    pub async fn call(&mut self, req: Request) -> Result<Reply> {
        self.link.tx.send(req).map_err(|_| anyhow!("connection lost"))?;
        match tokio::time::timeout(Duration::from_secs(12), self.link.rx.recv()).await {
            Ok(Some(Reply::Listed { mut sessions, unread })) => {
                sessions.iter_mut().for_each(|s| s.unread = unread.contains(&s.id));
                Ok(Reply::Sessions(sessions))
            }
            Ok(Some(r)) => Ok(r),
            Ok(None) => bail!("connection lost"),
            Err(_) => bail!("server is not responding"),
        }
    }
}

/// Greet the daemon, offering to speak `version`.
pub async fn greet(link: &mut Link<Request, Reply>, version: u32) -> Result<Greeting> {
    link.tx.send(Request::Hello { version })?;
    match link.rx.recv().await {
        Some(Reply::Hello { version: v, host }) if v == version => Ok(Greeting::Ready { host }),
        Some(Reply::Hello { version: v, .. }) if (MIN_VERSION..version).contains(&v) => {
            Ok(Greeting::Older(v))
        }
        Some(Reply::Hello { version: v, .. }) => bail!(
            "protocol mismatch (daemon {v}, client {VERSION}): install the same tether \
             on both, then restart the daemon there"
        ),
        _ => bail!("connection closed during the handshake"),
    }
}

/// The command that runs `tether <subcommand>` on a server, for any login shell.
pub fn remote_command(tether: Option<&str>, subcommand: &str) -> String {
    let bin = tether.unwrap_or("tether");
    // Non-interactive shells often miss the directories tether is installed in.
    format!(
        "exec sh -c 'PATH=\"$PATH:$HOME/.cargo/bin:$HOME/.local/bin:/usr/local/bin:/opt/homebrew/bin\"; \
         exec {bin} {subcommand}'"
    )
}

/// Discard anything a login script prints before the proxy starts.
pub async fn skip_to_magic(r: &mut (impl AsyncRead + Unpin)) -> Result<()> {
    let mut seen = Vec::new();
    while !seen.ends_with(MAGIC) {
        if seen.len() > 64 * 1024 {
            bail!("unexpected output");
        }
        seen.push(r.read_u8().await?);
    }
    Ok(())
}

pub fn random_id() -> u64 {
    getrandom::u64().expect("system random number generator")
}
