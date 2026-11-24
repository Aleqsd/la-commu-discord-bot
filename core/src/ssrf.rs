//! SSRF checks applied before every fetch hop (design 5.1, spec §7.2).
//!
//! A Worker cannot resolve DNS or see the peer address, so only literal checks remain:
//! the scheme, IP literals (which must be global per Python 3.13.2's `ipaddress.is_global`),
//! `localhost` names, and the account's own hostnames.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// `(network, prefix length)` blocks.
type V4Net = (u32, u8);
type V6Net = (u128, u8);

/// `_IPv4Constants._private_networks` (Python 3.13.2).
const V4_PRIVATE: &[V4Net] = &[
    (0x0000_0000, 8),  // 0.0.0.0/8
    (0x0A00_0000, 8),  // 10.0.0.0/8
    (0x7F00_0000, 8),  // 127.0.0.0/8
    (0xA9FE_0000, 16), // 169.254.0.0/16
    (0xAC10_0000, 12), // 172.16.0.0/12
    (0xC000_0000, 24), // 192.0.0.0/24
    (0xC000_00AA, 31), // 192.0.0.170/31
    (0xC000_0200, 24), // 192.0.2.0/24
    (0xC0A8_0000, 16), // 192.168.0.0/16
    (0xC612_0000, 15), // 198.18.0.0/15
    (0xC633_6400, 24), // 198.51.100.0/24
    (0xCB00_7100, 24), // 203.0.113.0/24
    (0xF000_0000, 4),  // 240.0.0.0/4
    (0xFFFF_FFFF, 32), // 255.255.255.255/32
];
/// `_IPv4Constants._private_networks_exceptions`.
const V4_PRIVATE_EXCEPTIONS: &[V4Net] = &[(0xC000_0009, 32), (0xC000_000A, 32)];
/// `_IPv4Constants._public_network` (100.64.0.0/10): neither private nor global.
const V4_SHARED: V4Net = (0x6440_0000, 10);

/// `_IPv6Constants._private_networks` (Python 3.13.2).
const V6_PRIVATE: &[V6Net] = &[
    (0x0000_0000_0000_0000_0000_0000_0000_0001, 128), // ::1/128
    (0x0000_0000_0000_0000_0000_0000_0000_0000, 128), // ::/128
    (0x0000_0000_0000_0000_0000_FFFF_0000_0000, 96),  // ::ffff:0:0/96
    (0x0064_FF9B_0001_0000_0000_0000_0000_0000, 48),  // 64:ff9b:1::/48
    (0x0100_0000_0000_0000_0000_0000_0000_0000, 64),  // 100::/64
    (0x2001_0000_0000_0000_0000_0000_0000_0000, 23),  // 2001::/23
    (0x2001_0DB8_0000_0000_0000_0000_0000_0000, 32),  // 2001:db8::/32
    (0x2002_0000_0000_0000_0000_0000_0000_0000, 16),  // 2002::/16
    (0x3FFF_0000_0000_0000_0000_0000_0000_0000, 20),  // 3fff::/20
    (0xFC00_0000_0000_0000_0000_0000_0000_0000, 7),   // fc00::/7
    (0xFE80_0000_0000_0000_0000_0000_0000_0000, 10),  // fe80::/10
];
/// `_IPv6Constants._private_networks_exceptions`.
const V6_PRIVATE_EXCEPTIONS: &[V6Net] = &[
    (0x2001_0001_0000_0000_0000_0000_0000_0001, 128), // 2001:1::1/128
    (0x2001_0001_0000_0000_0000_0000_0000_0002, 128), // 2001:1::2/128
    (0x2001_0003_0000_0000_0000_0000_0000_0000, 32),  // 2001:3::/32
    (0x2001_0004_0112_0000_0000_0000_0000_0000, 48),  // 2001:4:112::/48
    (0x2001_0020_0000_0000_0000_0000_0000_0000, 28),  // 2001:20::/28
    (0x2001_0030_0000_0000_0000_0000_0000_0000, 28),  // 2001:30::/28
];

fn in_v4(ip: u32, (net, len): V4Net) -> bool {
    let mask = if len == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(len))
    };
    ip & mask == net
}

fn in_v6(ip: u128, (net, len): V6Net) -> bool {
    let mask = if len == 0 {
        0
    } else {
        u128::MAX << (128 - u32::from(len))
    };
    ip & mask == net
}

/// Python `IPv4Address.is_global`.
pub fn is_global_v4(ip: Ipv4Addr) -> bool {
    let v = u32::from(ip);
    let private = V4_PRIVATE.iter().any(|&n| in_v4(v, n))
        && !V4_PRIVATE_EXCEPTIONS.iter().any(|&n| in_v4(v, n));
    !in_v4(v, V4_SHARED) && !private
}

/// Python `IPv6Address.is_global` (IPv4-mapped addresses use the IPv4 rules).
pub fn is_global_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ipv4_mapped(ip) {
        return is_global_v4(v4);
    }
    let v = u128::from(ip);
    let private = V6_PRIVATE.iter().any(|&n| in_v6(v, n))
        && !V6_PRIVATE_EXCEPTIONS.iter().any(|&n| in_v6(v, n));
    !private
}

/// `IPv6Address.ipv4_mapped`: the IPv4 address of `::ffff:a.b.c.d`.
pub fn ipv4_mapped(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let v = u128::from(ip);
    if v >> 32 == 0xFFFF {
        u32::try_from(v & 0xFFFF_FFFF).ok().map(Ipv4Addr::from)
    } else {
        None
    }
}

/// Python `ipaddress.ip_address(...).is_global`, after mapping IPv4-mapped IPv6 to IPv4
/// (`scraping._ensure_global_address`).
pub fn is_global(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_global_v4(v4),
        IpAddr::V6(v6) => is_global_v6(v6),
    }
}

/// Why a hop is refused. `Display` gives the reason logged in `🚫 Refused to fetch {url}: {reason}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Not `http` or `https` (Python: `scheme '{scheme or 'none'}' is not allowed`).
    Scheme(String),
    /// No host (`URL has no host`).
    NoHost,
    /// An IP literal that is not globally reachable.
    NonPublic { host: String, ip: IpAddr },
    /// `localhost`, `localhost.` or a `.localhost` name.
    Localhost(String),
    /// One of the account's own hostnames (`zqsdev.com` and subdomains, `*.aleqsd.workers.dev`).
    OwnHost(String),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::Scheme(s) => {
                let shown = if s.is_empty() { "none" } else { s.as_str() };
                write!(f, "scheme '{shown}' is not allowed")
            }
            Refusal::NoHost => f.write_str("URL has no host"),
            Refusal::NonPublic { host, ip } => {
                let shown = match ip {
                    IpAddr::V6(v6) => {
                        ipv4_mapped(*v6).map_or_else(|| v6.to_string(), |v4| v4.to_string())
                    }
                    IpAddr::V4(v4) => v4.to_string(),
                };
                write!(f, "host '{host}' resolves to non-public address {shown}")
            }
            Refusal::Localhost(host) | Refusal::OwnHost(host) => {
                write!(f, "host '{host}' is not allowed")
            }
        }
    }
}

/// Domains (and their subdomains) on this Cloudflare account that a fetch must never reach (m3).
const OWN_DOMAINS: &[&str] = &["zqsdev.com"];
/// Suffixes whose subdomains belong to this account (`*.aleqsd.workers.dev`).
const OWN_SUFFIXES: &[&str] = &[".aleqsd.workers.dev"];

fn is_localhost(host: &str) -> bool {
    let h = host.strip_suffix('.').unwrap_or(host);
    h == "localhost" || h.ends_with(".localhost")
}

fn is_own_host(host: &str) -> bool {
    let h = host.strip_suffix('.').unwrap_or(host);
    OWN_DOMAINS
        .iter()
        .any(|d| h == *d || h.strip_suffix(d).is_some_and(|rest| rest.ends_with('.')))
        || OWN_SUFFIXES.iter().any(|s| h.ends_with(s))
}

/// Checks one hop (a WHATWG-parsed URL) before any request is sent.
pub fn check_url(url: &url::Url) -> Result<(), Refusal> {
    let scheme = url.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(Refusal::Scheme(scheme.to_string()));
    }
    let host_text = url.host_str().unwrap_or("").to_string();
    match url.host() {
        None => Err(Refusal::NoHost),
        Some(url::Host::Ipv4(v4)) => {
            if is_global_v4(v4) {
                Ok(())
            } else {
                Err(Refusal::NonPublic {
                    host: host_text,
                    ip: IpAddr::V4(v4),
                })
            }
        }
        Some(url::Host::Ipv6(v6)) => {
            if is_global_v6(v6) {
                Ok(())
            } else {
                Err(Refusal::NonPublic {
                    host: host_text,
                    ip: IpAddr::V6(v6),
                })
            }
        }
        Some(url::Host::Domain(d)) => {
            if d.is_empty() {
                Err(Refusal::NoHost)
            } else if is_localhost(d) {
                Err(Refusal::Localhost(d.to_string()))
            } else if is_own_host(d) {
                Err(Refusal::OwnHost(d.to_string()))
            } else {
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn global(s: &str) -> bool {
        is_global(s.parse().unwrap())
    }

    #[test]
    fn python_is_global_table() {
        // spec §7.2, probed with Python 3.13.
        for (addr, want) in [
            ("0.0.0.0", false),
            ("10.1.2.3", false),
            ("100.64.0.1", false),
            ("127.0.0.1", false),
            ("169.254.169.254", false),
            ("172.16.0.1", false),
            ("172.32.0.1", true),
            ("192.0.0.1", false),
            ("192.0.0.9", true),
            ("192.0.0.10", true),
            ("192.0.0.170", false),
            ("192.0.2.1", false),
            ("198.51.100.1", false),
            ("203.0.113.1", false),
            ("192.88.99.1", true),
            ("192.168.1.1", false),
            ("198.18.0.1", false),
            ("224.0.0.1", true),
            ("239.255.255.250", true),
            ("240.0.0.1", false),
            ("255.255.255.255", false),
            ("93.184.216.34", true),
            ("::", false),
            ("::1", false),
            ("::ffff:127.0.0.1", false),
            ("::ffff:8.8.8.8", true),
            ("64:ff9b::1", true),
            ("64:ff9b:1::1", false),
            ("100::1", false),
            ("2001::1", false),
            ("2001:db8::1", false),
            ("2002::1", false),
            ("2001:1::1", true),
            ("2001:3::1", true),
            ("2001:4:112::1", true),
            ("2001:20::1", true),
            ("2001:30::1", true),
            ("3fff::1", false),
            ("fc00::1", false),
            ("fd00::1", false),
            ("fe80::1", false),
            ("fec0::1", true),
            ("ff02::1", true),
            ("2606:4700::1111", true),
        ] {
            assert_eq!(global(addr), want, "{addr}");
        }
    }

    fn check(u: &str) -> Result<(), Refusal> {
        check_url(&url::Url::parse(u).unwrap())
    }

    #[test]
    fn refuses_non_public_literals_and_own_hosts() {
        for u in [
            "http://127.0.0.1/",
            "http://localhost/",
            "http://localhost./x",
            "http://api.localhost/",
            "http://10.0.0.5/",
            "http://192.168.1.10/",
            "http://169.254.169.254/latest",
            "http://[::1]/",
            "http://[fe80::1]/",
            "http://2130706433/",
            "http://0x7f000001/",
            "http://[::ffff:127.0.0.1]/",
            "https://zqsdev.com/",
            "https://api.zqsdev.com/x",
            "https://la-commu-discord-bot.aleqsd.workers.dev/health",
        ] {
            assert!(check(u).is_err(), "{u}");
        }
        for u in [
            "https://jobs.lever.co/x",
            "http://93.184.216.34/",
            "https://notzqsdev.com/",
            "https://[2606:4700::1111]/",
        ] {
            assert_eq!(check(u), Ok(()), "{u}");
        }
        assert_eq!(
            check("ftp://x.com/").unwrap_err().to_string(),
            "scheme 'ftp' is not allowed"
        );
        assert_eq!(
            check("http://2130706433/").unwrap_err().to_string(),
            "host '127.0.0.1' resolves to non-public address 127.0.0.1"
        );
        assert_eq!(
            check("http://[::ffff:127.0.0.1]/").unwrap_err().to_string(),
            "host '[::ffff:7f00:1]' resolves to non-public address 127.0.0.1"
        );
    }
}
