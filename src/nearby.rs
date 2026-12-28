//! Announcing this machine's daemon on the local network, and finding others.
//! See `tether_core::nearby`. Only names travel this way: connections are SSH's.

use crate::config::{Config, Server};
use crate::paths;
use anyhow::{Context, Result, bail};
use mdns_sd::{HostnameResolutionEvent, IfKind, ScopedIp, ServiceDaemon, ServiceEvent, ServiceInfo};
use std::collections::BTreeMap;
use std::io::Write;
use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tether_core::client::Changed;
pub use tether_core::nearby::*;

/// How often the daemon looks whether the configuration was changed.
const CHECK: Duration = Duration::from_secs(3);

fn service() -> String {
    format!("{SERVICE}.local.")
}

fn mdns() -> Result<ServiceDaemon> {
    let d = ServiceDaemon::new()?;
    d.disable_interface(vec![IfKind::LoopbackV4, IfKind::LoopbackV6])?;
    Ok(d)
}

/// The host name this machine's daemon announces, made up on first use.
pub fn own_host() -> Result<String> {
    let path = paths::state_dir()?.join("nearby-id");
    // Written elsewhere first, so that nobody reads half of it.
    if !path.exists() {
        let new = path.with_extension(format!("new{}", std::process::id()));
        let mut f =
            std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&new)?;
        write!(f, "{:016x}", tether_core::proto::random_id())?;
        // Unlike a rename, this keeps one that somebody else just made.
        let linked = std::fs::hard_link(&new, &path);
        let _ = std::fs::remove_file(&new);
        if let Err(e) = linked
            && e.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(e).with_context(|| path.display().to_string());
        }
    }
    let text = std::fs::read_to_string(&path).with_context(|| path.display().to_string())?;
    let id = u64::from_str_radix(text.trim(), 16).with_context(|| path.display().to_string())?;
    Ok(host(id))
}

/// Announces until dropped.
struct Announcement {
    mdns: ServiceDaemon,
    fullname: String,
}

impl Announcement {
    fn start(port: u16) -> Result<Announcement> {
        let (name, user) = (paths::hostname(), paths::account().name);
        let host = own_host()?;
        let Some(me) = Nearby::new(&host, port, &name, &user) else {
            bail!("the user name \"{user}\" or port {port} cannot be announced");
        };
        let instance = host.trim_end_matches(".local");
        let info = ServiceInfo::new(
            &service(),
            instance,
            &format!("{host}."),
            (),
            port,
            &[(NAME, me.name.as_str()), (USER, me.user.as_str())][..],
        )?;
        // Each network is told only the addresses this machine has there.
        let info = info.enable_addr_auto();
        let fullname = info.get_fullname().to_owned();
        let mdns = mdns()?;
        mdns.register(info)?;
        eprintln!("broadcasting on the local network as {} ({})", me.name, me.address());
        Ok(Announcement { mdns, fullname })
    }
}

impl Drop for Announcement {
    fn drop(&mut self) {
        // Say goodbye, so that clients forget it at once.
        if let Ok(done) = self.mdns.unregister(&self.fullname) {
            let _ = done.recv_timeout(Duration::from_millis(500));
        }
        let _ = self.mdns.shutdown();
    }
}

/// Announce this machine's daemon while the configuration says so. Follows
/// changes to it, as restarting the daemon would end what runs in it.
pub async fn broadcast() {
    let changed = || {
        let m = std::fs::metadata(paths::config_file()).ok()?;
        Some((m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()))
    };
    let mut seen = None;
    let mut wanted = None;
    let mut on: Option<(u16, Announcement)> = None;
    let mut trouble = String::new();
    loop {
        let now = Some(changed());
        if now != seen {
            seen = now;
            match Config::load() {
                Ok(c) => wanted = c.broadcast.then_some(c.broadcast_port),
                Err(e) => eprintln!("configuration not used for broadcasting: {e:#}"),
            }
        }
        if on.as_ref().map(|o| o.0) != wanted {
            // The old one ends first. This blocks for a moment.
            let old = on.take();
            let started = tokio::task::spawn_blocking(move || {
                if old.is_some() {
                    eprintln!("no longer broadcasting");
                }
                drop(old);
                wanted.map(|port| Announcement::start(port).map(|a| (port, a))).transpose()
            });
            match started.await {
                Ok(Ok(a)) => on = a,
                Ok(Err(e)) => {
                    // Tried again, as the network may not be up yet.
                    let e = format!("{e:#}");
                    if e != trouble {
                        eprintln!("not broadcasting: {e}");
                        trouble = e;
                    }
                }
                Err(_) => return,
            }
        }
        tokio::time::sleep(CHECK).await;
    }
}

/// Keeps a list of the servers on the local network until dropped.
pub struct Browser {
    mdns: ServiceDaemon,
    found: Arc<Mutex<BTreeMap<String, Nearby>>>,
    own: Option<String>,
}

impl Browser {
    /// `changed` is called when there is one more or less.
    pub fn start(changed: Changed) -> Result<Browser> {
        let mdns = mdns()?;
        let events = mdns.browse(&service())?;
        let found = Arc::new(Mutex::new(BTreeMap::new()));
        let list = found.clone();
        // Ends when `mdns` is shut down.
        std::thread::spawn(move || {
            while let Ok(e) = events.recv() {
                let mut list = list.lock().unwrap();
                let before = list.clone();
                match e {
                    ServiceEvent::ServiceResolved(s) => {
                        let text = |k| s.get_property_val_str(k).unwrap_or_default();
                        match Nearby::new(&s.host, s.port, text(NAME), text(USER)) {
                            Some(n) if list.len() < MOST || list.contains_key(&s.fullname) => {
                                list.insert(s.fullname.clone(), n);
                            }
                            Some(_) => {}
                            None => {
                                list.remove(&s.fullname);
                            }
                        }
                    }
                    ServiceEvent::ServiceRemoved(_, name) => {
                        list.remove(&name);
                    }
                    _ => {}
                }
                let news = *list != before;
                drop(list);
                if news {
                    changed();
                }
            }
        });
        Ok(Browser { mdns, found, own: own_host().ok() })
    }

    /// All that are there now, this machine included.
    pub fn all(&self) -> Vec<Nearby> {
        let mut all: Vec<_> = self.found.lock().unwrap().values().cloned().collect();
        all.sort();
        all.dedup();
        all
    }

    /// Those that could be added: neither this machine nor in `servers`.
    pub fn new_ones<'a>(&self, servers: impl IntoIterator<Item = &'a Server>) -> Vec<Nearby> {
        let mut known: Vec<String> = servers.into_iter().map(|s| s.host().to_ascii_lowercase()).collect();
        known.extend(self.own.clone());
        self.all().into_iter().filter(|n| !known.contains(&n.host)).collect()
    }

    /// Whether this machine's own announcement is heard.
    pub fn hears_own(&self) -> Option<Nearby> {
        self.all().into_iter().find(|n| Some(&n.host) == self.own.as_ref())
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.mdns.shutdown();
    }
}

/// The current address of a server that announces `host`. Blocks for up to
/// three seconds.
pub fn resolve(host: &str, port: u16) -> Option<String> {
    let mdns = mdns().ok()?;
    let events = mdns.resolve_hostname(&format!("{host}."), Some(3000)).ok()?;
    let mut found: Vec<ScopedIp> = vec![];
    let mut deadline = Instant::now() + Duration::from_secs(3);
    while let Ok(e) = events.recv_deadline(deadline) {
        match e {
            HostnameResolutionEvent::AddressesFound(_, a) => {
                if found.is_empty() {
                    // The others, if any, are on their way.
                    deadline = Instant::now() + Duration::from_millis(200);
                }
                found.extend(a.into_iter().filter(|a| !found.contains(a)).collect::<Vec<_>>());
            }
            HostnameResolutionEvent::SearchTimeout(_) | HostnameResolutionEvent::SearchStopped(_) => break,
            _ => {}
        }
    }
    let _ = mdns.shutdown();
    let mut found: Vec<_> = found.iter().map(|a| (rank(a.to_ip_addr()), a.to_string())).collect();
    found.sort();
    found.dedup();
    let answers = |a: &str| {
        let Ok(mut all) = (a, port).to_socket_addrs() else { return false };
        all.any(|a| TcpStream::connect_timeout(&a, Duration::from_millis(1500)).is_ok())
    };
    // ssh takes only one. With a choice, see which can be reached from here.
    let best = if found.len() > 1 { found.iter().position(|a| answers(&a.1)).unwrap_or(0) } else { 0 };
    (!found.is_empty()).then(|| found.swap_remove(best).1)
}

/// The likeliest to work first.
fn rank(a: IpAddr) -> u8 {
    match a {
        IpAddr::V4(a) if !a.is_link_local() => 0,
        IpAddr::V6(a) if !a.is_unicast_link_local() => 1,
        IpAddr::V4(_) => 2,
        IpAddr::V6(_) => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_in_order_of_preference() {
        let mut all = ["fe80::1", "169.254.1.1", "fd00::1", "192.168.1.2"].map(|a| a.parse().unwrap());
        all.sort_by_key(|a| rank(*a));
        assert_eq!(all.map(|a| a.to_string()), ["192.168.1.2", "fd00::1", "169.254.1.1", "fe80::1"]);
    }
}
