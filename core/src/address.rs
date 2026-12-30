use std::{fmt, net::Ipv6Addr};

use serde::{Deserialize, Serialize};

/// Where to reach a collaborator: a hostname (`mycomputer.local`) or an IP address, plus a port.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PeerAddress {
    pub host: String,
    pub port: u16,
}

impl PeerAddress {
    pub const DEFAULT_PORT: u16 = 9999;

    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self { host: host.into(), port }
    }

    /// Accepts `host`, `host:port`, an IPv6 address, or `[IPv6]:port`. Returns None if it is none of these.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (host, port) = if let Some(rest) = text.strip_prefix('[') {
            let (host, rest) = rest.split_once(']')?;
            let port = if rest.is_empty() { None } else { Some(rest.strip_prefix(':')?) };
            (Self::ipv6(host)?, port)
        } else if text.matches(':').count() > 1 {
            (Self::ipv6(text)?, None)
        } else {
            let (host, port) = match text.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (text, None),
            };
            let host = host.strip_suffix('.').unwrap_or(host);
            (Self::is_valid_name(host).then_some(host)?, port)
        };
        let port = match port {
            // `parse` would also take "+80".
            Some(port) if port.bytes().all(|byte| byte.is_ascii_digit()) => {
                port.parse().ok().filter(|port| *port > 0)?
            }
            Some(_) => return None,
            None => Self::DEFAULT_PORT,
        };
        Some(Self::new(host, port))
    }

    /// Link-local addresses can name a network interface, as in `fe80::1%wlan0`.
    fn ipv6(text: &str) -> Option<&str> {
        let address = text.split_once('%').map_or(text, |(address, _)| address);
        address.parse::<Ipv6Addr>().ok().map(|_| text)
    }

    fn is_valid_name(host: &str) -> bool {
        let labels: Vec<&str> = host.split('.').collect();
        if host.chars().count() > 253 || labels.iter().any(|label| label.is_empty() || label.chars().count() > 63) {
            return false;
        }
        if labels.iter().all(|label| label.chars().all(|c| c.is_ascii_digit())) {
            // Looks like an IPv4 address, so it has to be a complete one.
            return labels.len() == 4 && labels.iter().all(|label| label.parse::<u8>().is_ok());
        }
        labels.iter().all(|label| label.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_'))
    }
}

/// The port is left out when it is the default.
impl fmt::Display for PeerAddress {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        if self.port == Self::DEFAULT_PORT {
            f.write_str(&self.host)
        } else if self.host.contains(':') {
            write!(f, "[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts() {
        for (text, host, port) in [
            ("mycomputer.local", "mycomputer.local", 9999),
            ("  mycomputer.local. ", "mycomputer.local", 9999),
            ("mycomputer.local:8888", "mycomputer.local", 8888),
            ("192.168.1.20", "192.168.1.20", 9999),
            ("192.168.1.20:1234", "192.168.1.20", 1234),
            ("fe80::1", "fe80::1", 9999),
            ("fe80::1%wlan0", "fe80::1%wlan0", 9999),
            ("[fe80::1]:1234", "fe80::1", 1234),
        ] {
            let address = PeerAddress::parse(text).expect(text);
            assert_eq!(address, PeerAddress::new(host, port));
            assert_eq!(PeerAddress::parse(&address.to_string()), Some(address));
        }
    }

    #[test]
    fn rejects() {
        for text in [
            "",
            " ",
            "my computer.local",
            "192.168.1",
            "192.168.1.300",
            "host:0",
            "host:70000",
            "host:abc",
            "host:+80",
            "host:",
            "http://host",
            "a..b",
            "[fe80::1",
            "[host]:80",
            "1:2:3",
        ] {
            assert_eq!(PeerAddress::parse(text), None, "{text}");
        }
    }
}
