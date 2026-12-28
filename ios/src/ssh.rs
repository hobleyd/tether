//! Reaching a daemon over SSH. iOS has no `ssh` to run, so the app speaks the
//! protocol itself, with a key of its own and host keys pinned per server.

use crate::servers::Server;
use anyhow::{Context, Result, anyhow, bail};
use russh::client::{self, AuthResult, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::{Algorithm, HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate};
use russh::{ChannelMsg, ChannelReadHalf, ChannelWriteHalf};
use std::borrow::Cow;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tether_core::proto::*;
use tether_core::screen::clean;
use tokio::io::{AsyncWriteExt, DuplexStream};

/// The server has not been connected to before; the user must decide.
#[derive(Debug)]
pub struct NewHostKey {
    pub key: String,
    pub fingerprint: String,
}

/// The server does not accept this phone's key (yet).
#[derive(Debug)]
pub struct KeyRefused;

impl fmt::Display for NewHostKey {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "new host key {}", self.fingerprint)
    }
}
impl fmt::Display for KeyRefused {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("the server does not accept this iPhone's key")
    }
}
impl std::error::Error for NewHostKey {}
impl std::error::Error for KeyRefused {}

pub fn new_key() -> Result<PrivateKey> {
    let mut seed = [0; 32];
    for part in seed.chunks_mut(8) {
        part.copy_from_slice(&random_id().to_le_bytes());
    }
    let pair = russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&seed);
    let mut key = PrivateKey::from(pair);
    key.set_comment("tether-iphone");
    Ok(key)
}

/// The line that goes into `authorized_keys`.
pub fn public_line(key: &PrivateKey) -> Result<String> {
    Ok(key.public_key().to_openssh()?)
}

/// Compares the server's key with the one the user accepted.
struct Checker {
    expected: Option<String>,
    seen: Arc<Mutex<Option<PublicKey>>>,
}

fn bare(key: &PublicKey) -> String {
    let mut key = key.clone();
    key.set_comment("");
    key.to_openssh().unwrap_or_default().trim().to_owned()
}

impl client::Handler for Checker {
    type Error = anyhow::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else { return Ok(false) };
        let ok = self.expected.as_deref() == Some(bare(key).as_str());
        *self.seen.lock().unwrap() = Some(key.clone());
        Ok(ok)
    }
}

/// Open the SSH connection, without logging in.
async fn dial(server: &Server) -> Result<Handle<Checker>> {
    let mut config = client::Config::default();
    config.nodelay = true;
    // A server has several keys. Ask for the kind that was accepted.
    if let Some(known) = server.host_key.as_deref().and_then(|k| PublicKey::from_openssh(k).ok()) {
        let same = |a: &Algorithm| match (a, known.algorithm()) {
            (Algorithm::Rsa { .. }, Algorithm::Rsa { .. }) => true,
            (a, b) => *a == b,
        };
        let (mut first, rest): (Vec<_>, Vec<_>) = config.preferred.key.iter().cloned().partition(|a| same(a));
        first.extend(rest);
        config.preferred.key = Cow::Owned(first);
    }
    let seen = Arc::new(Mutex::new(None));
    let checker = Checker { expected: server.host_key.clone(), seen: seen.clone() };
    let address = (server.host.as_str(), server.port);
    // The name of one found on the local network means nothing to anyone.
    let found = tether_core::nearby::is_nearby(&server.host);
    let shown = if found { &server.name } else { &server.host };
    let result =
        tokio::time::timeout(Duration::from_secs(12), client::connect(Arc::new(config), address, checker));
    let result = result.await.map_err(|_| anyhow!("{shown} did not answer"))?;
    let seen = seen.lock().unwrap().take();
    match (result, seen) {
        (Ok(h), _) => Ok(h),
        (Err(_), Some(key)) if server.host_key.is_none() => {
            let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
            Err(NewHostKey { key: bare(&key), fingerprint }.into())
        }
        (Err(_), Some(key)) if server.host_key != Some(bare(&key)) => bail!(
            "the host key of {shown} has changed, so this may be another machine. If you expected that, \
             remove the server and add it again. New key: {}",
            key.fingerprint(HashAlg::Sha256)
        ),
        (Err(e), _) => Err(e).with_context(|| format!("connecting to {shown}")),
    }
}

async fn log_in(server: &Server, key: &PrivateKey) -> Result<Handle<Checker>> {
    let mut ssh = dial(server).await?;
    let key = PrivateKeyWithHashAlg::new(Arc::new(key.clone()), None);
    match ssh.authenticate_publickey(&server.user, key).await? {
        AuthResult::Success => Ok(ssh),
        AuthResult::Failure { .. } => Err(KeyRefused.into()),
    }
}

/// Connect to the daemon on `server`, starting it if needed.
pub async fn connect(server: &Server, key: &PrivateKey) -> Result<Conn> {
    let attempt = async {
        let ssh = log_in(server, key).await?;
        let mut version = VERSION;
        loop {
            let mut link = proxy(&ssh, server).await?;
            match greet(&mut link, version).await? {
                Greeting::Ready { host } => return Ok(Conn::new(link, host, version, ssh)),
                // An older daemon hangs up on newer clients, so call again.
                Greeting::Older(v) => version = v,
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(25), attempt).await.unwrap_or_else(|_| Err(anyhow!("timed out")))
}

/// Run `tether proxy` on the server and talk to it.
async fn proxy(ssh: &Handle<Checker>, server: &Server) -> Result<Link<Request, Reply>> {
    let (read, write) = open(ssh, remote_command(server.remote_path.as_deref(), "proxy")).await?;
    let (pipe, mut stdout) = tokio::io::duplex(64 * 1024);
    let pump = tokio::spawn(pump(read, pipe));
    if skip_to_magic(&mut stdout).await.is_ok() {
        return Ok(Link::new(stdout, write.make_writer()));
    }
    drop(stdout);
    let end = pump.await?;
    match end.status {
        Some(126 | 127) => bail!("tether is not installed on {} (or not on its PATH)", server.name),
        _ if end.message.is_empty() => bail!("the connection closed before tether started"),
        _ => bail!(end.message),
    }
}

async fn open(
    ssh: &Handle<Checker>,
    command: String,
) -> Result<(ChannelReadHalf, ChannelWriteHalf<client::Msg>)> {
    let channel = ssh.channel_open_session().await?;
    channel.exec(false, command).await?;
    Ok(channel.split())
}

struct End {
    status: Option<u32>,
    /// The last line of stderr: it is what explains a failure.
    message: String,
}

/// Copy a command's output into `to` until it ends.
async fn pump(mut from: ChannelReadHalf, mut to: DuplexStream) -> End {
    let mut end = End { status: None, message: String::new() };
    let mut open = true;
    while let Some(m) = from.wait().await {
        match m {
            // Once the other side is gone only the exit status matters.
            ChannelMsg::Data { data } if open => open = to.write_all(&data).await.is_ok(),
            ChannelMsg::ExtendedData { data, .. } => {
                let text = String::from_utf8_lossy(&data);
                if let Some(l) = text.lines().rev().find(|l| !l.trim().is_empty()) {
                    end.message = clean(l.trim(), 200);
                }
            }
            ChannelMsg::Eof => {
                let _ = to.shutdown().await;
            }
            ChannelMsg::ExitStatus { exit_status } => end.status = Some(exit_status),
            _ => {}
        }
    }
    end
}

/// Log in once with a password to add this phone's key, as ssh-copy-id does.
/// The password is used here and not kept.
pub async fn install_key(server: &Server, key: &PrivateKey, password: &str) -> Result<()> {
    let line = public_line(key)?;
    let attempt = async {
        let mut ssh = dial(server).await?;
        if !with_password(&mut ssh, &server.user, password).await? {
            bail!("the server did not accept that password");
        }
        let (read, _write) = open(&ssh, install_script(&line)).await?;
        let (pipe, _out) = tokio::io::duplex(64 * 1024);
        let end = pump(read, pipe).await;
        match end.status {
            Some(0) => Ok(()),
            _ => bail!("could not add the key: {}", end.message),
        }
    };
    tokio::time::timeout(Duration::from_secs(30), attempt).await.unwrap_or_else(|_| Err(anyhow!("timed out")))
}

/// Append `line` to `authorized_keys` unless it is there, whatever the login shell.
/// The line holds only base64, spaces and our fixed comment.
fn install_script(line: &str) -> String {
    format!(
        "exec sh -c 'umask 077; k=\"{line}\"; f=\"$HOME/.ssh/authorized_keys\"; \
         mkdir -p \"$HOME/.ssh\" && touch \"$f\" || exit 1; grep -qxF \"$k\" \"$f\" && exit 0; \
         [ -z \"$(tail -c 1 \"$f\")\" ] || echo >> \"$f\"; echo \"$k\" >> \"$f\"'"
    )
}

async fn with_password(ssh: &mut Handle<Checker>, user: &str, password: &str) -> Result<bool> {
    if ssh.authenticate_password(user, password).await?.success() {
        return Ok(true);
    }
    // Some servers ask for the password as a question instead.
    let mut r = ssh.authenticate_keyboard_interactive_start(user, None).await?;
    for _ in 0..4 {
        r = match r {
            KeyboardInteractiveAuthResponse::Success => return Ok(true),
            KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
            KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                // Only answer hidden questions, which is how passwords are asked for.
                let answers = prompts
                    .iter()
                    .map(|p| if p.echo { String::new() } else { password.to_owned() })
                    .collect();
                ssh.authenticate_keyboard_interactive_respond(answers).await?
            }
        };
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installing_the_key_keeps_the_others() {
        let home = tempfile::tempdir().unwrap();
        let line = public_line(&new_key().unwrap()).unwrap();
        assert!(line.starts_with("ssh-ed25519 ") && line.ends_with(" tether-iphone"), "{line}");
        let run = || {
            let mut c = std::process::Command::new("sh");
            assert!(
                c.arg("-c").arg(install_script(&line)).env("HOME", home.path()).status().unwrap().success()
            );
        };
        let file = home.path().join(".ssh/authorized_keys");
        run();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), format!("{line}\n"));
        // No final newline, as some editors leave it.
        std::fs::write(&file, "ssh-rsa other").unwrap();
        run();
        run();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), format!("ssh-rsa other\n{line}\n"));
    }
}
