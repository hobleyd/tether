//! Keeps the session list of one server up to date while it is on screen.

use crate::client::Changed;
use crate::servers::Server;
use crate::ssh::{self, Conn, KeyRefused, NewHostKey};
use anyhow::{Result, anyhow, bail};
use russh::keys::PrivateKey;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tether_core::proto::*;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

const REFRESH: Duration = Duration::from_secs(3);

#[derive(Clone, PartialEq, Debug)]
pub enum Status {
    Connecting,
    Online,
    Offline(String),
    /// First contact: the user must accept this key.
    Untrusted {
        key: String,
        fingerprint: String,
    },
    /// This phone's key is not in `authorized_keys`.
    Refused,
}

#[derive(Clone)]
pub struct View {
    pub status: Status,
    pub sessions: Vec<SessionInfo>,
}

type Call = (Request, oneshot::Sender<Result<Reply>>);

pub struct Host {
    pub server: Server,
    view: Arc<Mutex<View>>,
    calls: mpsc::UnboundedSender<Call>,
    active: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Drop for Host {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Host {
    pub fn start(rt: &Handle, server: Server, key: Arc<PrivateKey>, active: bool, changed: Changed) -> Host {
        let view = Arc::new(Mutex::new(View { status: Status::Connecting, sessions: vec![] }));
        let (calls, calls_rx) = mpsc::unbounded_channel();
        let (active, active_rx) = watch::channel(active);
        let worker = Worker { server: server.clone(), key, view: view.clone(), changed };
        let task = rt.spawn(worker.run(calls_rx, active_rx));
        Host { server, view, calls, active, task }
    }

    pub fn view(&self) -> View {
        self.view.lock().unwrap().clone()
    }

    /// Off while the list is not visible: the connection is closed, which
    /// saves battery and suits an app that may be suspended at any time.
    pub fn set_active(&self, on: bool) {
        self.active.send_if_modified(|a| std::mem::replace(a, on) != on);
    }

    /// Update now; also retries a failed connection immediately.
    pub fn refresh(&self) {
        let _ = self.calls.send((Request::List, oneshot::channel().0));
    }

    pub fn call(&self, req: Request) -> impl Future<Output = Result<Reply>> + Send + 'static {
        let (tx, rx) = oneshot::channel();
        let sent = self.calls.send((req, tx));
        async move {
            sent.map_err(|_| anyhow!("not connected"))?;
            match tokio::time::timeout(Duration::from_secs(15), rx).await {
                Ok(Ok(Ok(Reply::Error(e)))) => bail!(e),
                Ok(Ok(r)) => r,
                _ => bail!("the server is not responding"),
            }
        }
    }
}

struct Worker {
    server: Server,
    key: Arc<PrivateKey>,
    view: Arc<Mutex<View>>,
    changed: Changed,
}

impl Worker {
    fn update(&self, f: impl FnOnce(&mut View)) {
        f(&mut self.view.lock().unwrap());
        (self.changed)();
    }

    async fn run(self, mut calls: mpsc::UnboundedReceiver<Call>, mut active: watch::Receiver<bool>) {
        let mut failures = 0u32;
        loop {
            if active.wait_for(|a| *a).await.is_err() {
                return;
            }
            let connected = tokio::select! {
                _ = hidden(&mut active) => continue,
                r = ssh::connect(&self.server, &self.key) => r,
            };
            let error = match connected {
                Ok(conn) => {
                    failures = 0;
                    match self.serve(conn, &mut calls, &mut active).await {
                        Ok(()) => continue,
                        Err(e) => e,
                    }
                }
                Err(e) => e,
            };
            let status = if let Some(n) = error.downcast_ref::<NewHostKey>() {
                Status::Untrusted { key: n.key.clone(), fingerprint: n.fingerprint.clone() }
            } else if error.is::<KeyRefused>() {
                Status::Refused
            } else {
                Status::Offline(format!("{error:#}"))
            };
            // Retrying cannot help until the user acts.
            let waits_for_user = !matches!(status, Status::Offline(_));
            self.update(|v| v.status = status);
            let wait =
                Duration::from_secs(if waits_for_user { 3600 } else { (2 << failures.min(4)).min(30) });
            failures += 1;
            let retry = tokio::time::sleep(wait);
            tokio::pin!(retry);
            loop {
                tokio::select! {
                    _ = &mut retry => break,
                    r = active.changed() => if r.is_err() { return } else { break },
                    call = calls.recv() => match call {
                        None => return,
                        Some((Request::List, _)) => {
                            self.update(|v| v.status = Status::Connecting);
                            break;
                        }
                        Some((_, reply)) => { let _ = reply.send(Err(anyhow!("not connected"))); }
                    }
                }
            }
        }
    }

    /// Returns normally once the list is no longer visible.
    async fn serve(
        &self,
        mut conn: Conn,
        calls: &mut mpsc::UnboundedReceiver<Call>,
        active: &mut watch::Receiver<bool>,
    ) -> Result<()> {
        loop {
            if let Reply::Sessions(s) = ask(&mut conn, Request::List).await? {
                self.update(|v| *v = View { status: Status::Online, sessions: s });
            }
            tokio::select! {
                _ = tokio::time::sleep(REFRESH) => {}
                _ = hidden(active) => return Ok(()),
                call = calls.recv() => {
                    let Some((req, reply)) = call else { return Ok(()) };
                    if matches!(req, Request::List) {
                        continue;
                    }
                    let r = ask(&mut conn, req).await;
                    let failed = r.is_err();
                    let _ = reply.send(r);
                    if failed {
                        bail!("connection lost");
                    }
                }
            }
        }
    }
}

async fn hidden(active: &mut watch::Receiver<bool>) {
    let _ = active.wait_for(|a| !*a).await;
}

async fn ask(conn: &mut Conn, req: Request) -> Result<Reply> {
    conn.link.tx.send(req).map_err(|_| anyhow!("connection lost"))?;
    match tokio::time::timeout(Duration::from_secs(10), conn.link.rx.recv()).await {
        Ok(Some(r)) => Ok(r),
        Ok(None) => bail!("connection lost"),
        Err(_) => bail!("the server is not responding"),
    }
}
