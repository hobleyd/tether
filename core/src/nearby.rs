//! Servers that announce themselves on the local network with mDNS, so that
//! they can be found without a DNS entry or a fixed address.
//!
//! A server announces a host name of its own that never changes, and clients
//! keep that name and look its address up each time they connect. Nothing in an
//! announcement is trusted: as with any address, SSH's host key decides.

use crate::screen::clean;

pub const SERVICE: &str = "_tether._tcp";
/// The keys of what is announced besides the host name and SSH port.
pub const NAME: &str = "name";
pub const USER: &str = "user";

/// More than anyone has; keeps a hostile network from filling the list.
pub const MOST: usize = 50;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Nearby {
    /// What to call it: the machine's name.
    pub name: String,
    pub user: String,
    /// `tether-<id>.local`
    pub host: String,
    /// Where its SSH server listens.
    pub port: u16,
}

/// The host name a server with this id announces.
pub fn host(id: u64) -> String {
    format!("tether-{id:016x}.local")
}

/// Whether a host name is one that a server announced.
pub fn is_nearby(host: &str) -> bool {
    let id = host.strip_prefix("tether-").and_then(|h| h.strip_suffix(".local"));
    // A server that found its name taken adds a number.
    id.is_some_and(|i| {
        (1..=40).contains(&i.len()) && i.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    })
}

/// A value from a DNS-SD text record: strings `key=value`, each after its length.
pub fn value(mut record: &[u8], key: &str) -> Option<String> {
    while let Some((&len, rest)) = record.split_first() {
        let (entry, rest) = rest.split_at_checked(len as usize)?;
        if let Some(at) = entry.iter().position(|&b| b == b'=')
            && entry[..at].eq_ignore_ascii_case(key.as_bytes())
        {
            return Some(String::from_utf8_lossy(&entry[at + 1..]).into_owned());
        }
        record = rest;
    }
    None
}

impl Nearby {
    /// From an announcement, unless something is wrong with it.
    pub fn new(host: &str, port: u16, name: &str, user: &str) -> Option<Nearby> {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        // This ends up in an ssh command line.
        let ok = |c: char| c.is_alphanumeric() || "._-+".contains(c);
        let user_ok = (1..=64).contains(&user.len()) && !user.starts_with('-') && user.chars().all(ok);
        if !is_nearby(&host) || port == 0 || !user_ok {
            return None;
        }
        let name: String =
            clean(name, 40).chars().map(|c| if c.is_whitespace() || c == ':' { '-' } else { c }).collect();
        let name = if name.is_empty() { host.clone() } else { name };
        Some(Nearby { name, user: user.into(), host, port })
    }

    /// As ssh takes it.
    pub fn address(&self) -> String {
        format!("{}@{}", self.user, self.host)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn announcements_are_checked() {
        let host = host(0xab);
        assert_eq!(host, "tether-00000000000000ab.local");
        let n = Nearby::new(&format!("{host}."), 22, "my box:\x1b1", "me.too").unwrap();
        assert_eq!((n.name.as_str(), n.address()), ("my-box-1", format!("me.too@{host}")));
        assert_eq!(Nearby::new(&host, 22, "", "me").unwrap().name, host);
        assert!(Nearby::new(&host, 0, "a", "me").is_none());
        for user in ["", "-oProxyCommand=x", "a b", "a@b", "a;b"] {
            assert!(Nearby::new(&host, 22, "a", user).is_none(), "{user}");
        }
        for host in ["bank.example.com", "printer.local", "tether-.local", "tether-a.b.local", "tether-a"] {
            assert!(Nearby::new(host, 22, "a", "me").is_none(), "{host}");
        }
        assert!(is_nearby("tether-00000000000000ab-2.local"));
    }

    #[test]
    fn text_records() {
        let r = b"\x04flag\x06name=a\x09user=b=cd";
        assert_eq!((value(r, NAME), value(r, USER)), (Some("a".into()), Some("b=cd".into())));
        assert_eq!((value(r, "flag"), value(b"", NAME)), (None, None));
        // Shorter than it says.
        assert_eq!(value(b"\x20name=a", NAME), None);
    }
}
