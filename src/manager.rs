//! Keeps the session list of each server up to date in the background.

use crate::proto::*;
use crate::transport::Target;
use anyhow::{Result, anyhow, bail};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tether_core::client::Changed;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

#[derive(Clone, PartialEq)]
pub enum Status {
    Connecting,
    Online,
    Offline(String),
}

#[derive(Clone)]
pub struct View {
    pub status: Status,
    pub host: String,
    pub sessions: Vec<SessionInfo>,
}

type Call = (Request, oneshot::Sender<Result<Reply>>);

pub struct Manager {
    pub target: Target,
    view: Arc<Mutex<View>>,
    calls: mpsc::Sender<Call>,
    paused: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl Drop for Manager {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Manager {
    /// `changed` is called when the view may look different.
    pub fn start(target: Target, changed: Changed) -> Manager {
        let view = View { status: Status::Connecting, host: String::new(), sessions: vec![] };
        let view = Arc::new(Mutex::new(view));
        let paused = Arc::new(AtomicBool::new(false));
        let (calls, rx) = mpsc::channel(8);
        let task = tokio::spawn(run(target.clone(), view.clone(), paused.clone(), rx, changed));
        Manager { target, view, calls, paused, task }
    }

    pub fn view(&self) -> View {
        self.view.lock().unwrap().clone()
    }

    /// Show a name learned elsewhere without waiting for the next refresh.
    pub fn renamed(&self, id: SessionId, name: &str) {
        for s in self.view.lock().unwrap().sessions.iter_mut().filter(|s| s.id == id) {
            s.name = name.to_owned();
        }
    }

    /// While paused, connections stay up but the list is not refreshed.
    pub fn pause(&self, on: bool) {
        self.paused.store(on, Ordering::Relaxed);
        if !on {
            self.refresh();
        }
    }

    /// Update now; also retries a failed connection immediately.
    pub fn refresh(&self) {
        let _ = self.calls.try_send((Request::List, oneshot::channel().0));
    }

    pub async fn call(&self, req: Request) -> Result<Reply> {
        let (tx, rx) = oneshot::channel();
        self.calls.send((req, tx)).await.map_err(|_| anyhow!("not connected"))?;
        match tokio::time::timeout(Duration::from_secs(15), rx).await {
            Ok(Ok(Ok(Reply::Error(e)))) => bail!(e),
            Ok(Ok(r)) => r,
            _ => bail!("server is not responding"),
        }
    }
}

async fn run(
    target: Target,
    view: Arc<Mutex<View>>,
    paused: Arc<AtomicBool>,
    mut calls: mpsc::Receiver<Call>,
    changed: Changed,
) {
    let mut failures = 0u32;
    loop {
        let error = match target.connect().await {
            Ok(mut conn) => {
                failures = 0;
                view.lock().unwrap().host = conn.host.clone();
                loop {
                    let quiet = paused.load(Ordering::Relaxed);
                    let request = if quiet { Request::Ping } else { Request::List };
                    match conn.call(request).await {
                        Ok(Reply::Sessions(s)) => {
                            {
                                let mut v = view.lock().unwrap();
                                v.status = Status::Online;
                                v.sessions = s;
                            }
                            changed();
                        }
                        Ok(_) => {}
                        Err(e) => break e,
                    }
                    let wait = Duration::from_secs(if quiet { 5 } else { 2 });
                    if let Ok(call) = tokio::time::timeout(wait, calls.recv()).await {
                        let Some((req, reply)) = call else { return };
                        if matches!(req, Request::List) {
                            continue;
                        }
                        let r = conn.call(req).await;
                        let failed = r.is_err();
                        let _ = reply.send(r);
                        if failed {
                            break anyhow!("connection lost");
                        }
                    }
                }
            }
            Err(e) => e,
        };
        view.lock().unwrap().status = Status::Offline(format!("{error:#}"));
        changed();
        let retry = tokio::time::sleep(Duration::from_secs((2 << failures.min(4)).min(30)));
        failures += 1;
        tokio::pin!(retry);
        loop {
            tokio::select! {
                _ = &mut retry => break,
                call = calls.recv() => match call {
                    None => return,
                    Some((Request::List, _)) => {
                        view.lock().unwrap().status = Status::Connecting;
                        changed();
                        break;
                    }
                    Some((_, reply)) => { let _ = reply.send(Err(anyhow!("not connected"))); }
                }
            }
        }
    }
}
