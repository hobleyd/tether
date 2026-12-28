//! The client's list of servers.

use crate::paths;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

pub const LOCAL: &str = "local";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Clear the terminal's own scrollback when attaching, so it holds only
    /// the attached session's history.
    #[serde(default = "yes")]
    pub clear_scrollback: bool,
    /// Read by this machine's daemon: keep sessions on disk, so they come back
    /// after a reboot. This includes their scrollback.
    #[serde(default = "yes")]
    pub save_sessions: bool,
    /// Read by this machine's daemon: announce it on the local network, so
    /// that clients find it without a DNS entry or fixed address.
    #[serde(default, skip_serializing_if = "is_no")]
    pub broadcast: bool,
    /// Where this machine's SSH server listens, to announce.
    #[serde(default = "ssh_port", skip_serializing_if = "is_ssh_port")]
    pub broadcast_port: u16,
    /// SSH client to run.
    #[serde(default = "ssh")]
    pub ssh: String,
    #[serde(default, rename = "server")]
    pub servers: Vec<Server>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    pub name: String,
    /// `user@host`, or a `Host` alias from ~/.ssh/config.
    pub ssh: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Path of `tether` on the server, if it is not on the usual paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_path: Option<String>,
    /// Extra arguments for ssh.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ssh_args: Vec<String>,
}

fn yes() -> bool {
    true
}
// Left out of the file unless set, as older versions refuse what they don't know.
fn is_no(b: &bool) -> bool {
    !b
}
fn ssh_port() -> u16 {
    22
}
fn is_ssh_port(p: &u16) -> bool {
    *p == ssh_port()
}
fn ssh() -> String {
    "ssh".into()
}

impl Server {
    /// From what the user typed. Without a name it gets the host's.
    pub fn typed(name: &str, ssh: &str, port: Option<u16>) -> Server {
        let mut s = Server { name: name.into(), ssh: ssh.into(), port, remote_path: None, ssh_args: vec![] };
        if name.is_empty() {
            s.name = s.host().into();
        }
        s
    }

    /// The host in `ssh`, which may be an alias.
    pub fn host(&self) -> &str {
        self.ssh.rsplit('@').next().unwrap_or(&self.ssh)
    }

    pub fn check(&self) -> Result<()> {
        let plain = |s: &str| !s.is_empty() && !s.chars().any(|c| c.is_control() || c.is_whitespace());
        if !plain(&self.name) || self.name.contains(':') {
            bail!("server names cannot be empty or contain spaces or colons");
        }
        if self.name == LOCAL {
            bail!("\"{LOCAL}\" always means this machine");
        }
        // A leading dash would be read by ssh as an option.
        if !plain(&self.ssh) || self.ssh.starts_with('-') {
            bail!("SSH destination must look like user@host or a host alias");
        }
        if let Some(p) = &self.remote_path {
            // This goes through a shell on the server.
            let ok = |c: char| c.is_ascii_alphanumeric() || "/._-+~@".contains(c);
            if p.is_empty() || p.starts_with('-') || !p.chars().all(ok) {
                bail!("remote_path contains unsupported characters");
            }
        }
        Ok(())
    }
}

impl Config {
    pub fn load() -> Result<Config> {
        let path = paths::config_file();
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).with_context(|| path.display().to_string()),
        };
        let c: Config = toml::from_str(&text).with_context(|| path.display().to_string())?;
        for (i, s) in c.servers.iter().enumerate() {
            s.check().with_context(|| format!("server \"{}\" in {}", s.name, path.display()))?;
            if c.servers[..i].iter().any(|o| o.name == s.name) {
                bail!("server \"{}\" appears twice in {}", s.name, path.display());
            }
        }
        Ok(c)
    }

    fn save(&self) -> Result<()> {
        let path = paths::config_file();
        // Follow a symlinked config (dotfiles) instead of replacing the link.
        let path = path.canonicalize().unwrap_or(path);
        let dir = path.parent().context("config path has no directory")?;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        let mut f =
            std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(toml::to_string_pretty(self)?.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub fn set_broadcast(&mut self, on: bool, port: Option<u16>) -> Result<()> {
        self.broadcast = on;
        self.broadcast_port = port.unwrap_or(self.broadcast_port);
        self.save()
    }

    pub fn add(&mut self, s: Server) -> Result<()> {
        s.check()?;
        if self.servers.iter().any(|o| o.name == s.name) {
            bail!("there is already a server named \"{}\"", s.name);
        }
        self.servers.push(s);
        self.save()
    }

    pub fn remove(&mut self, name: &str) -> Result<()> {
        let before = self.servers.len();
        self.servers.retain(|s| s.name != name);
        if self.servers.len() == before {
            bail!("no server named \"{name}\"");
        }
        self.save()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_dangerous_servers() {
        let s = |name: &str, ssh: &str, path: Option<&str>| Server {
            name: name.into(),
            ssh: ssh.into(),
            port: None,
            remote_path: path.map(Into::into),
            ssh_args: vec![],
        };
        assert!(s("a", "me@host", Some("~/bin/tether")).check().is_ok());
        assert!(s("a", "-oProxyCommand=evil", None).check().is_err());
        assert!(s("a", "host", Some("x; rm -rf ~")).check().is_err());
        assert!(s("local", "host", None).check().is_err());
        assert!(s("a:b", "host", None).check().is_err());
    }

    #[test]
    fn older_versions_can_read_the_file_until_broadcasting_is_used() {
        let mut c: Config = toml::from_str("").unwrap();
        assert!(!c.broadcast && c.broadcast_port == 22);
        assert!(!toml::to_string(&c).unwrap().contains("broadcast"));
        (c.broadcast, c.broadcast_port) = (true, 2222);
        let c: Config = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
        assert!(c.broadcast && c.broadcast_port == 2222);
    }
}
