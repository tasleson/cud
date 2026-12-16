//! Which network addresses a fetch may reach.
//!
//! A page fetch is a request the model chose, so it must not become a way into the machine's
//! own network: loopback services, cloud metadata endpoints (`169.254.169.254`), the LAN.
//! The rules look at the resolved address, never at the hostname, and see through the
//! IPv6 forms that embed an IPv4 address (mapped, NAT64, 6to4).

use ipnet::IpNet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use std::sync::LazyLock;

/// Address ranges a fetch refuses by default, with what each is.
const BLOCKED: &[(&str, &str)] = &[
    ("0.0.0.0/8", "unspecified"),
    ("10.0.0.0/8", "private"),
    ("100.64.0.0/10", "carrier-grade NAT"),
    ("127.0.0.0/8", "loopback"),
    ("169.254.0.0/16", "link-local"),
    ("172.16.0.0/12", "private"),
    ("192.0.0.0/24", "reserved for protocol assignments"),
    ("192.0.2.0/24", "documentation"),
    ("192.88.99.0/24", "deprecated 6to4 relay anycast"),
    ("192.168.0.0/16", "private"),
    ("198.18.0.0/15", "benchmarking"),
    ("198.51.100.0/24", "documentation"),
    ("203.0.113.0/24", "documentation"),
    ("224.0.0.0/4", "multicast"),
    ("240.0.0.0/4", "reserved"),
    ("::/128", "unspecified"),
    ("::1/128", "loopback"),
    ("64:ff9b:1::/48", "NAT64 local-use"),
    ("100::/64", "discard-only"),
    ("2001::/32", "Teredo tunnel"),
    ("2001:db8::/32", "documentation"),
    ("fc00::/7", "unique local"),
    ("fe80::/10", "link-local"),
    ("fec0::/10", "site-local"),
    ("ff00::/8", "multicast"),
];

static BLOCKED_NETS: LazyLock<Vec<(IpNet, &'static str)>> = LazyLock::new(|| {
    BLOCKED
        .iter()
        .map(|(net, reason)| (net.parse().expect("BLOCKED holds valid networks"), *reason))
        .collect()
});

/// An address a fetch refused, and why.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "{ip} is a {reason} address, which web fetches do not reach; to allow it, add its host or network to `allow` in the [web] config"
)]
pub struct Blocked {
    pub ip: IpAddr,
    pub reason: &'static str,
}

/// The IPv4 address an IPv6 address stands for (mapped `::ffff:a.b.c.d`, the deprecated
/// IPv4-compatible `::a.b.c.d`, IPv4-translated (SIIT) `::ffff:0:a.b.c.d`, NAT64
/// `64:ff9b::/96`, 6to4 `2002::/16`), so the IPv4 rules apply to it as well. (Teredo and
/// the NAT64 local-use prefix hide it too well to be read, and are blocked outright
/// instead.)
fn embedded_v4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let o = ip.octets();
    if let Some(v4) = ip.to_ipv4_mapped() {
        Some(v4)
    } else if o[..12] == [0, 0x64, 0xff, 0x9b, 0, 0, 0, 0, 0, 0, 0, 0]
        || o[..12] == [0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0, 0]
    {
        Some(Ipv4Addr::new(o[12], o[13], o[14], o[15]))
    } else if o[..12] == [0; 12] && !matches!(o[12..], [0, 0, 0, 0 | 1]) {
        // `::` and `::1` are the unspecified and loopback addresses, not IPv4-compatible
        Some(Ipv4Addr::new(o[12], o[13], o[14], o[15]))
    } else if o[..2] == [0x20, 0x02] {
        Some(Ipv4Addr::new(o[2], o[3], o[4], o[5]))
    } else {
        None
    }
}

/// Why `ip` is off limits by default, or `None` for an ordinary public address.
pub fn blocked_reason(ip: IpAddr) -> Option<&'static str> {
    if let IpAddr::V6(v6) = ip
        && let Some(v4) = embedded_v4(v6)
        && let Some(reason) = blocked_reason(IpAddr::V4(v4))
    {
        return Some(reason);
    }
    BLOCKED_NETS
        .iter()
        .find(|(net, _)| net.contains(&ip))
        .map(|(_, reason)| *reason)
}

/// One entry of the `allow` list.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Allowed {
    /// A host name (`localhost`, `*.corp.example`): any address it resolves to is fine.
    Host(String),
    /// An address or network: that address is fine for any host name.
    Net(IpNet),
}

/// Blocked ranges plus the user's exceptions to them.
#[derive(Debug, Clone, Default)]
pub struct AddressPolicy {
    allowed: Vec<Allowed>,
}

/// A host name as compared: lower case, no trailing dot.
fn normalise_host(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

impl AddressPolicy {
    /// Parse the `allow` entries: an IP address, a CIDR network, a host name, or a host
    /// name pattern starting with `*.` (which also covers the bare domain).
    pub fn new(entries: &[String]) -> Result<AddressPolicy, String> {
        let mut allowed = Vec::new();
        for raw in entries {
            let entry = raw.trim();
            if entry.is_empty() {
                return Err("an `allow` entry is empty".into());
            }
            if let Ok(net) = IpNet::from_str(entry) {
                allowed.push(Allowed::Net(net));
            } else if let Ok(ip) = IpAddr::from_str(entry) {
                allowed.push(Allowed::Net(IpNet::from(ip)));
            } else if entry.contains('/') || entry.contains(':') {
                return Err(format!(
                    "`{entry}` is neither a host name nor a CIDR network"
                ));
            } else {
                allowed.push(Allowed::Host(normalise_host(entry)));
            }
        }
        Ok(AddressPolicy { allowed })
    }

    fn host_allowed(&self, host: &str) -> bool {
        let host = normalise_host(host);
        self.allowed.iter().any(|a| match a {
            Allowed::Host(pattern) => match pattern.strip_prefix("*.") {
                Some(domain) => {
                    host == domain
                        || host
                            .strip_suffix(domain)
                            .is_some_and(|prefix| prefix.ends_with('.'))
                }
                None => host == *pattern,
            },
            Allowed::Net(_) => false,
        })
    }

    fn net_allowed(&self, ip: IpAddr) -> bool {
        // an allowed IPv4 network also covers the IPv6 forms of its addresses
        let v4 = match ip {
            IpAddr::V6(v6) => embedded_v4(v6).map(IpAddr::V4),
            IpAddr::V4(_) => None,
        };
        self.allowed.iter().any(|a| match a {
            Allowed::Net(net) => net.contains(&ip) || v4.is_some_and(|v| net.contains(&v)),
            Allowed::Host(_) => false,
        })
    }

    /// May a connection to `ip`, reached through `host`, be made?
    pub fn check(&self, host: &str, ip: IpAddr) -> Result<(), Blocked> {
        match blocked_reason(ip) {
            Some(reason) if !self.host_allowed(host) && !self.net_allowed(ip) => {
                Err(Blocked { ip, reason })
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn classifier_table() {
        let cases = [
            ("8.8.8.8", None),
            ("1.1.1.1", None),
            ("93.184.216.34", None),
            ("2606:4700:4700::1111", None),
            ("172.32.0.1", None),
            ("100.63.255.255", None),
            ("100.128.0.1", None),
            ("0.0.0.0", Some("unspecified")),
            ("10.1.2.3", Some("private")),
            ("172.16.0.1", Some("private")),
            ("172.31.255.255", Some("private")),
            ("192.168.1.1", Some("private")),
            ("100.64.0.1", Some("carrier-grade NAT")),
            ("100.127.255.255", Some("carrier-grade NAT")),
            ("127.0.0.1", Some("loopback")),
            ("127.255.255.254", Some("loopback")),
            ("169.254.169.254", Some("link-local")),
            ("224.0.0.1", Some("multicast")),
            ("239.255.255.250", Some("multicast")),
            ("255.255.255.255", Some("reserved")),
            ("198.19.0.1", Some("benchmarking")),
            ("::", Some("unspecified")),
            ("::1", Some("loopback")),
            ("fe80::1", Some("link-local")),
            ("fd12:3456::1", Some("unique local")),
            ("fc00::1", Some("unique local")),
            ("ff02::1", Some("multicast")),
            ("2001:db8::1", Some("documentation")),
            // IPv4 inside IPv6
            ("::ffff:127.0.0.1", Some("loopback")),
            ("::ffff:10.0.0.1", Some("private")),
            ("::ffff:169.254.169.254", Some("link-local")),
            ("::ffff:7f00:1", Some("loopback")),
            ("::ffff:8.8.8.8", None),
            ("64:ff9b::7f00:1", Some("loopback")),
            ("64:ff9b::808:808", None),
            ("2002:7f00:1::1", Some("loopback")),
            ("2002:808:808::1", None),
            // IPv4-compatible (`::/96`): the IPv4 part is checked
            ("::127.0.0.1", Some("loopback")),
            ("::7f00:1", Some("loopback")),
            ("::10.0.0.1", Some("private")),
            ("::169.254.169.254", Some("link-local")),
            ("::192.168.1.1", Some("private")),
            ("::808:808", None),
            ("::2", Some("unspecified")), // 0.0.0.2 is in 0.0.0.0/8
            // IPv4-translated (SIIT, `::ffff:0:0:0/96`)
            ("::ffff:0:127.0.0.1", Some("loopback")),
            ("::ffff:0:a9fe:a9fe", Some("link-local")),
            ("::ffff:0:10.0.0.1", Some("private")),
            ("::ffff:0:808:808", None),
            // ranges that are blocked whatever they hold
            ("2001::1", Some("Teredo tunnel")),
            (
                "2001:0:4136:e378:8000:63bf:3fff:fdd2",
                Some("Teredo tunnel"),
            ),
            ("2001:1::1", None),
            ("64:ff9b:1::1", Some("NAT64 local-use")),
            ("64:ff9b:1:ffff::8.8.8.8", Some("NAT64 local-use")),
            ("64:ff9b:2::1", None),
            ("192.88.99.1", Some("deprecated 6to4 relay anycast")),
            ("192.88.98.255", None),
            ("192.88.100.0", None),
        ];
        for (addr, want) in cases {
            assert_eq!(blocked_reason(ip(addr)), want, "{addr}");
        }
    }

    #[test]
    fn allowlist_table() {
        // (allow entries, host, address, allowed)
        let cases: &[(&[&str], &str, &str, bool)] = &[
            (&[], "example.com", "127.0.0.1", false),
            (&[], "example.com", "93.184.216.34", true),
            (&["127.0.0.1"], "127.0.0.1", "127.0.0.1", true),
            (&["127.0.0.1"], "127.0.0.1", "127.0.0.2", false),
            (&["10.0.0.0/8"], "intranet", "10.4.5.6", true),
            (&["10.0.0.0/8"], "intranet", "11.4.5.6", true),
            (&["10.0.0.0/8"], "intranet", "192.168.0.1", false),
            // an IPv4 network covers the mapped form of its addresses
            (&["10.0.0.0/8"], "intranet", "::ffff:10.0.0.9", true),
            (&["10.0.0.0/8"], "intranet", "::10.0.0.9", true),
            (&["10.0.0.0/8"], "intranet", "::11.0.0.9", true),
            (&["2001::/32"], "teredo", "2001::5", true),
            (&["localhost"], "localhost", "127.0.0.1", true),
            (&["localhost"], "LOCALHOST.", "::1", true),
            (&["localhost"], "evil.example", "127.0.0.1", false),
            (&["*.corp.example"], "wiki.corp.example", "10.0.0.5", true),
            (&["*.corp.example"], "corp.example", "10.0.0.5", true),
            (&["*.corp.example"], "evilcorp.example", "10.0.0.5", false),
            (&["fd00::/8"], "box", "fd12::1", true),
            // allowing one host does not allow what it is redirected to
            (&["localhost"], "127.0.0.1", "127.0.0.1", false),
        ];
        for (entries, host, addr, ok) in cases {
            let entries: Vec<String> = entries.iter().map(|s| s.to_string()).collect();
            let policy = AddressPolicy::new(&entries).unwrap();
            assert_eq!(
                policy.check(host, ip(addr)).is_ok(),
                *ok,
                "{entries:?} {host} {addr}"
            );
        }
    }

    #[test]
    fn bad_allow_entries_are_refused_with_a_reason() {
        for bad in ["", "  ", "10.0.0.0/33", "a/b", "fe80::zz"] {
            let err = AddressPolicy::new(&[bad.to_string()]).unwrap_err();
            assert!(!err.is_empty(), "{bad:?}");
        }
    }

    #[test]
    fn the_message_says_how_to_allow() {
        let err = AddressPolicy::default()
            .check("metadata", ip("169.254.169.254"))
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("169.254.169.254") && msg.contains("link-local") && msg.contains("allow")
        );
    }
}
