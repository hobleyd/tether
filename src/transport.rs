//! Reaching a daemon: directly on this machine, or through the system's ssh.

use crate::config::{Config, LOCAL, Server};
use crate::nearby;
use crate::paths;
use crate::proto::*;
use anyhow::{Context, Result, anyhow, bail};
use std::io::{Read, Write};
use std::mem::ManuallyDrop;
use std::os::fd::FromRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

#[derive(Clone, Debug)]
pub enum Target {
    Local,
    Ssh { program: String, server: Server },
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
            match greet(&mut link, version).await? {
                Greeting::Ready { host } => return Ok(Conn::new(link, host, version, ssh)),
                // An older daemon hangs up on newer clients, so call again.
                Greeting::Older(v) => version = v,
            }
        }
    }

    /// The ssh process, if any, is killed when it is dropped.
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

/// The address of a server found on the local network, which may be another one
/// each time. Not every system's ssh can look its name up. Blocks for a while.
fn address(server: &Server) -> Option<String> {
    let host = server.host();
    nearby::is_nearby(host).then(|| nearby::resolve(host, server.port.unwrap_or(22))).flatten()
}

async fn find_address(server: &Server) -> Option<String> {
    let server = server.clone();
    tokio::task::spawn_blocking(move || address(&server)).await.ok().flatten()
}

/// ssh arguments that run `tether <subcommand>` on the server.
fn ssh_args(server: &Server, address: Option<&str>, interactive: bool, subcommand: &str) -> Vec<String> {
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
    if let Some(address) = address {
        opt(&format!("HostName={address}"));
        // Its key belongs to the name, whatever address it has today.
        opt(&format!("HostKeyAlias={}", server.host()));
    }
    if let Some(p) = server.port {
        a.extend(["-p".into(), p.to_string()]);
    }
    a.extend(server.ssh_args.iter().cloned());
    a.push("--".into());
    a.push(server.ssh.clone());
    a.push(remote_command(server.remote_path.as_deref(), subcommand));
    a
}

async fn connect_ssh(program: &str, server: &Server) -> Result<(Link<Request, Reply>, Child)> {
    let address = find_address(server).await;
    let mut child = Command::new(program)
        .args(ssh_args(server, address.as_deref(), false, "proxy"))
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
    if address.is_none() && nearby::is_nearby(server.host()) {
        bail!("{} was not found on this network", server.name);
    }
    let msg = last.lock().unwrap().clone();
    bail!("{}", if msg.is_empty() { "ssh connection failed".into() } else { msg });
}

/// Connect with ssh free to ask questions, such as whether to trust a host key,
/// through the program `askpass` (see SSH_ASKPASS in ssh(1)). For clients that
/// have no terminal.
pub async fn check_with_askpass(target: &Target, askpass: &Path) -> Result<()> {
    let Target::Ssh { program, server } = target else { return Ok(()) };
    let mut c = Command::new(program);
    let address = find_address(server).await;
    c.args(ssh_args(server, address.as_deref(), true, "--version")).stdin(Stdio::null()).kill_on_drop(true);
    c.env("SSH_ASKPASS", askpass).env("SSH_ASKPASS_REQUIRE", "force");
    // Tells a client that is its own askpass program what it is run for.
    c.env("TETHER_ASKPASS", "1");
    let out = tokio::time::timeout(Duration::from_secs(300), c.output()).await;
    let out = out.map_err(|_| anyhow!("timed out"))?.with_context(|| format!("running {program}"))?;
    if out.status.success() {
        return Ok(());
    }
    if matches!(out.status.code(), Some(126 | 127)) {
        bail!("Connected, but tether was not found on {}.", server.ssh);
    }
    let errors = String::from_utf8_lossy(&out.stderr);
    match errors.lines().rev().find(|l| !l.trim().is_empty()) {
        Some(l) => bail!(crate::screen::clean(l.trim(), 200)),
        None => bail!("ssh connection failed"),
    }
}

/// Run ssh attached to the terminal so the user can accept a host key or see
/// what is wrong. Returns whether tether answered.
pub fn check_interactively(target: &Target) -> bool {
    let Target::Ssh { program, server } = target else { return true };
    let args = ssh_args(server, address(server).as_deref(), true, "--version");
    match std::process::Command::new(program).args(args).status() {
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

static PROGRAM: OnceLock<PathBuf> = OnceLock::new();

/// Start this machine's daemon from `tether`, for clients that are another
/// program themselves.
pub fn set_program(tether: PathBuf) {
    let _ = PROGRAM.set(tether);
}

fn tether_program() -> std::io::Result<PathBuf> {
    PROGRAM.get().cloned().map_or_else(std::env::current_exe, Ok)
}

/// Connect to this machine's daemon, starting it if needed.
fn connect_local() -> Result<std::os::unix::net::UnixStream> {
    let socket = paths::socket()?;
    if let Ok(s) = std::os::unix::net::UnixStream::connect(&socket) {
        return Ok(s);
    }
    let log =
        std::fs::OpenOptions::new().create(true).append(true).open(paths::state_dir()?.join("daemon.log"))?;
    let mut cmd = std::process::Command::new(tether_program()?);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_found_server_is_dialled_by_address_and_trusted_by_name() {
        let host = nearby::host(7);
        let s = Server::typed("box", &format!("me@{host}"), Some(2222));
        let args = ssh_args(&s, Some("fe80::1%eth0"), false, "proxy");
        let has = |o: String| args.windows(2).any(|w| w[0] == "-o" && w[1] == o);
        assert!(has("HostName=fe80::1%eth0".into()) && has(format!("HostKeyAlias={host}")), "{args:?}");
        assert!(args.contains(&s.ssh));
        assert!(!ssh_args(&s, None, false, "proxy").iter().any(|a| a.starts_with("HostName")));
    }
}
