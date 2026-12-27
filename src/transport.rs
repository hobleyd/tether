//! Reaching a daemon: directly on this machine, or through the system's ssh.

use crate::config::{Config, LOCAL, Server};
use crate::paths;
use crate::proto::*;
use anyhow::{Context, Result, anyhow, bail};
use std::io::{Read, Write};
use std::mem::ManuallyDrop;
use std::os::fd::FromRawFd;
use std::os::unix::process::CommandExt;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};

#[derive(Clone, Debug)]
pub enum Target {
    Local,
    Ssh { program: String, server: Server },
}

pub struct Conn {
    pub link: Link<Request, Reply>,
    pub host: String,
    /// Killed when the connection is dropped.
    _ssh: Option<Child>,
}

impl Target {
    pub fn find(config: &Config, name: &str) -> Result<Target> {
        if name == LOCAL {
            return Ok(Target::Local);
        }
        let server = config.servers.iter().find(|s| s.name == name);
        let server = server.with_context(|| format!("no server named \"{name}\""))?.clone();
        Ok(Target::Ssh { program: config.ssh.clone(), server })
    }

    pub fn name(&self) -> &str {
        match self {
            Target::Local => LOCAL,
            Target::Ssh { server, .. } => &server.name,
        }
    }

    pub async fn connect(&self) -> Result<Conn> {
        tokio::time::timeout(Duration::from_secs(25), self.connect_inner())
            .await
            .unwrap_or_else(|_| Err(anyhow!("timed out")))
    }

    async fn connect_inner(&self) -> Result<Conn> {
        let mut version = VERSION;
        loop {
            let (mut link, ssh) = self.open().await?;
            link.tx.send(Request::Hello { version })?;
            match link.rx.recv().await {
                Some(Reply::Hello { version: v, host }) if v == version => {
                    return Ok(Conn { link, host, _ssh: ssh });
                }
                // An older daemon hangs up on newer clients, so call again.
                Some(Reply::Hello { version: v, .. }) if (MIN_VERSION..version).contains(&v) => version = v,
                Some(Reply::Hello { version: v, .. }) => bail!(
                    "protocol mismatch (daemon {v}, client {VERSION}): install the same tether \
                     on both, then restart the daemon there"
                ),
                _ => bail!("connection closed during the handshake"),
            }
        }
    }

    async fn open(&self) -> Result<(Link<Request, Reply>, Option<Child>)> {
        Ok(match self {
            Target::Local => {
                let std = tokio::task::spawn_blocking(connect_local).await??;
                std.set_nonblocking(true)?;
                let (r, w) = tokio::net::UnixStream::from_std(std)?.into_split();
                (Link::new(r, w), None)
            }
            Target::Ssh { program, server } => {
                let (link, child) = connect_ssh(program, server).await?;
                (link, Some(child))
            }
        })
    }
}

impl Conn {
    /// Send one request and wait for its reply. Not for attached connections.
    pub async fn call(&mut self, req: Request) -> Result<Reply> {
        self.link.tx.send(req).map_err(|_| anyhow!("connection lost"))?;
        match tokio::time::timeout(Duration::from_secs(12), self.link.rx.recv()).await {
            Ok(Some(r)) => Ok(r),
            Ok(None) => bail!("connection lost"),
            Err(_) => bail!("server is not responding"),
        }
    }
}

/// ssh arguments that run `tether <subcommand>` on the server.
fn ssh_args(server: &Server, interactive: bool, subcommand: &str) -> Vec<String> {
    let mut a: Vec<String> = vec!["-T".into(), "-x".into()];
    let mut opt = |o: &str| a.extend(["-o".into(), o.into()]);
    opt("ConnectTimeout=10");
    // Several connections run at once; only plain ones make sense here.
    opt("ClearAllForwardings=yes");
    // A stuck shared master would hang every reconnect.
    opt("ControlPath=none");
    if !interactive {
        opt("BatchMode=yes");
        opt("ServerAliveInterval=10");
        opt("ServerAliveCountMax=3");
    }
    if let Some(p) = server.port {
        a.extend(["-p".into(), p.to_string()]);
    }
    a.extend(server.ssh_args.iter().cloned());
    a.push("--".into());
    a.push(server.ssh.clone());
    // Non-interactive shells often miss the directories tether is installed in.
    let bin = server.remote_path.as_deref().unwrap_or("tether");
    a.push(format!(
        "exec sh -c 'PATH=\"$PATH:$HOME/.cargo/bin:$HOME/.local/bin:/usr/local/bin:/opt/homebrew/bin\"; \
         exec {bin} {subcommand}'"
    ));
    a
}

async fn connect_ssh(program: &str, server: &Server) -> Result<(Link<Request, Reply>, Child)> {
    let mut child = Command::new(program)
        .args(ssh_args(server, false, "proxy"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("running {program}"))?;
    let stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();

    // Keep the last line of stderr: it is what explains a failure.
    let last = Arc::new(Mutex::new(String::new()));
    let sink = last.clone();
    let errors = tokio::spawn(async move {
        while let Ok(Some(l)) = stderr.next_line().await {
            if !l.trim().is_empty() {
                *sink.lock().unwrap() = crate::screen::clean(l.trim(), 200);
            }
        }
    });

    if skip_to_magic(&mut stdout).await.is_ok() {
        return Ok((Link::new(stdout, stdin), child));
    }
    let status = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    let _ = tokio::time::timeout(Duration::from_millis(500), errors).await;
    if let Ok(Ok(s)) = status
        && matches!(s.code(), Some(126 | 127))
    {
        bail!("tether is not installed on {} (or not on its PATH)", server.ssh);
    }
    let msg = last.lock().unwrap().clone();
    bail!("{}", if msg.is_empty() { "ssh connection failed".into() } else { msg });
}

/// Discard anything a login script prints before the proxy starts.
async fn skip_to_magic(r: &mut (impl AsyncRead + Unpin)) -> Result<()> {
    let mut seen = Vec::new();
    while !seen.ends_with(MAGIC) {
        if seen.len() > 64 * 1024 {
            bail!("unexpected output");
        }
        seen.push(r.read_u8().await?);
    }
    Ok(())
}

/// Run ssh attached to the terminal so the user can accept a host key or see
/// what is wrong. Returns whether tether answered.
pub fn check_interactively(target: &Target) -> bool {
    let Target::Ssh { program, server } = target else { return true };
    match std::process::Command::new(program).args(ssh_args(server, true, "--version")).status() {
        Ok(s) if s.success() => true,
        Ok(s) if matches!(s.code(), Some(126 | 127)) => {
            println!("\nConnected, but tether was not found on {}.", server.ssh);
            println!("Install it there (cargo install --path .), or set remote_path in the config.");
            false
        }
        Ok(_) => false,
        Err(e) => {
            println!("could not run {program}: {e}");
            false
        }
    }
}

/// Connect to this machine's daemon, starting it if needed.
fn connect_local() -> Result<std::os::unix::net::UnixStream> {
    let socket = paths::socket()?;
    if let Ok(s) = std::os::unix::net::UnixStream::connect(&socket) {
        return Ok(s);
    }
    let log =
        std::fs::OpenOptions::new().create(true).append(true).open(paths::state_dir()?.join("daemon.log"))?;
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.arg("daemon").current_dir("/").stdin(Stdio::null()).stdout(Stdio::null()).stderr(log);
    // SAFETY: setsid is async-signal-safe. It detaches the daemon from this
    // terminal or ssh connection.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn().context("starting the daemon")?;
    // Reap it if it ends first, e.g. because another one won the race.
    std::thread::spawn(move || child.wait());
    for _ in 0..100 {
        std::thread::sleep(Duration::from_millis(50));
        if let Ok(s) = std::os::unix::net::UnixStream::connect(&socket) {
            return Ok(s);
        }
    }
    bail!("the daemon did not start; see {}", paths::state_dir()?.join("daemon.log").display())
}

/// `tether proxy`: join stdin and stdout to this machine's daemon.
pub fn proxy() -> Result<()> {
    let stream = connect_local()?;
    // Unbuffered: std's stdout would hold back partial lines.
    // SAFETY: both descriptors stay open for the life of the process.
    let (mut stdin, mut stdout) = unsafe {
        (ManuallyDrop::new(std::fs::File::from_raw_fd(0)), ManuallyDrop::new(std::fs::File::from_raw_fd(1)))
    };
    stdout.write_all(MAGIC)?;
    let up = stream.try_clone()?;
    std::thread::spawn(move || {
        copy(&mut *stdin, &up);
        std::process::exit(0);
    });
    copy(&stream, &mut *stdout);
    Ok(())
}

fn copy(mut from: impl Read, mut to: impl Write) {
    let mut buf = vec![0; 64 * 1024];
    loop {
        match from.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                if to.write_all(&buf[..n]).is_err() {
                    return;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}
