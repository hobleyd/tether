//! The servers the user added, kept in one file in the app's container.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Server {
    pub name: String,
    pub user: String,
    pub host: String,
    pub port: u16,
    /// Where tether is on the server, if not on the usual paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_path: Option<String>,
    /// The key the user accepted, in OpenSSH form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_key: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    pub font_size: Option<f64>,
    #[serde(default, rename = "server")]
    pub servers: Vec<Server>,
    #[serde(skip)]
    path: PathBuf,
}

impl Store {
    pub fn load(path: PathBuf) -> Result<Store> {
        let mut store = match std::fs::read_to_string(&path) {
            Ok(s) => toml::from_str(&s).with_context(|| path.display().to_string())?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Store::default(),
            Err(e) => return Err(e).with_context(|| path.display().to_string()),
        };
        store.path = path;
        Ok(store)
    }

    pub fn save(&self) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let new = self.path.with_extension("new");
        std::fs::write(&new, toml::to_string(self)?)?;
        std::fs::rename(&new, &self.path)?;
        Ok(())
    }

    /// Add a server, or replace the one with the same name.
    pub fn put(&mut self, server: Server) -> Result<()> {
        match self.servers.iter_mut().find(|s| s.name == server.name) {
            Some(s) => *s = server,
            None => self.servers.push(server),
        }
        self.save()
    }

    pub fn remove(&mut self, name: &str) -> Result<()> {
        self.servers.retain(|s| s.name != name);
        self.save()
    }
}

impl Server {
    /// From what was typed: `user@host`, `user@host:port` or `user@[v6]:port`.
    pub fn parse(name: &str, address: &str, remote_path: &str) -> Result<Server> {
        let address = address.trim();
        let address = address.strip_prefix("ssh://").unwrap_or(address);
        let Some((user, rest)) = address.rsplit_once('@') else {
            bail!("enter the address as user@host");
        };
        let (host, port) = match rest.strip_prefix('[') {
            Some(v6) => {
                let (host, port) = v6.split_once(']').context("the address is missing a ]")?;
                (host, port.strip_prefix(':'))
            }
            // More than one colon can only be a bare IPv6 address.
            None if rest.matches(':').count() == 1 => {
                let (host, port) = rest.split_once(':').unwrap();
                (host, Some(port))
            }
            None => (rest, None),
        };
        let port = match port {
            Some(p) => {
                p.parse().ok().filter(|&p| p != 0).with_context(|| format!("\"{p}\" is not a port"))?
            }
            None => 22,
        };
        if user.is_empty() || host.is_empty() || address.contains(char::is_whitespace) {
            bail!("enter the address as user@host");
        }
        let name = match name.trim() {
            "" => host.split('.').next().filter(|h| h.parse::<u8>().is_err()).unwrap_or(host),
            n => n,
        };
        let remote_path = Some(remote_path.trim().to_owned()).filter(|p| !p.is_empty());
        Ok(Server {
            name: name.into(),
            user: user.into(),
            host: host.into(),
            port,
            remote_path,
            host_key: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        let p = |a: &str| Server::parse("", a, "").map(|s| (s.name, s.user, s.host, s.port)).ok();
        let ok = |n: &str, u: &str, h: &str, p| Some((n.into(), u.into(), h.into(), p));
        assert_eq!(p(" me@box.example.com "), ok("box", "me", "box.example.com", 22));
        assert_eq!(p("me@box:2222"), ok("box", "me", "box", 2222));
        assert_eq!(p("me@192.168.1.5"), ok("192.168.1.5", "me", "192.168.1.5", 22));
        assert_eq!(p("me@[fe80::1]:23"), ok("fe80::1", "me", "fe80::1", 23));
        assert_eq!(p("me@fe80::1"), ok("fe80::1", "me", "fe80::1", 22));
        for bad in ["box", "me@", "@box", "me@box:x", "me@box:0", "me@a b"] {
            assert_eq!(p(bad), None, "{bad}");
        }
    }

    #[test]
    fn servers_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a/tether.toml");
        let mut s = Store::load(file.clone()).unwrap();
        let mut one = Server::parse("one", "me@one", "~/bin/tether").unwrap();
        s.put(one.clone()).unwrap();
        one.host_key = Some("ssh-ed25519 AAAA".into());
        s.put(one.clone()).unwrap();
        s.font_size = Some(13.0);
        s.save().unwrap();
        let mut s = Store::load(file.clone()).unwrap();
        assert_eq!((s.servers.as_slice(), s.font_size), ([one].as_slice(), Some(13.0)));
        s.remove("one").unwrap();
        assert!(Store::load(file).unwrap().servers.is_empty());
    }
}
