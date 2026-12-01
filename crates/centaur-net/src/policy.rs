//! Network scope rules used by manifests, policy, and `Net` capabilities.
//!
//! A rule is an IPv4 CIDR plus a TCP port. The manifest asks for the smallest
//! set it needs; policy supplies the largest set a role may hold; the kernel
//! checks the same type on every connect/bind. Keeping the type here means the
//! parser and the enforcement point cannot disagree about what a rule means.

use crate::Ipv4Addr;

/// An IPv4 prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cidr {
    /// Network address with host bits masked.
    pub network: Ipv4Addr,
    /// Prefix length, 0..=32.
    pub prefix: u8,
}

impl Cidr {
    /// Parse `a.b.c.d` (a `/32`) or `a.b.c.d/n`.
    pub fn parse(text: &str) -> Option<Self> {
        let (address, prefix) = match text.split_once('/') {
            Some((address, prefix)) => (address, parse_u8(prefix)?),
            None => (text, 32),
        };
        if prefix > 32 {
            return None;
        }
        let address = Ipv4Addr::parse(address)?;
        Some(Self {
            network: mask(address, prefix),
            prefix,
        })
    }

    /// Whether `address` is inside this prefix.
    pub fn contains(self, address: Ipv4Addr) -> bool {
        mask(address, self.prefix) == self.network
    }

    /// Whether every address in `other` is inside this prefix.
    pub fn contains_cidr(self, other: Cidr) -> bool {
        self.prefix <= other.prefix && self.contains(other.network)
    }
}

fn parse_u8(text: &str) -> Option<u8> {
    if text.is_empty() || text.len() > 3 {
        return None;
    }
    let mut value = 0u16;
    for byte in text.bytes() {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + u16::from(byte - b'0');
    }
    u8::try_from(value).ok()
}

fn mask(address: Ipv4Addr, prefix: u8) -> Ipv4Addr {
    let bits = u32::from_be_bytes(address.bytes());
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    Ipv4Addr::new((bits & mask).to_be_bytes())
}

/// One remote endpoint policy: a CIDR and a destination port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetRule {
    /// Allowed remote prefix.
    pub cidr: Cidr,
    /// Allowed destination port.
    pub port: u16,
}

impl NetRule {
    /// Parse `a.b.c.d[/n]:port`.
    pub fn parse(text: &str) -> Option<Self> {
        // The address may contain no ':' (IPv4), so the last colon is the
        // separator even when a prefix follows a slash.
        let (address, port) = text.rsplit_once(':')?;
        if port.is_empty() || port.len() > 5 {
            return None;
        }
        let port = port.parse::<u16>().ok()?;
        if port == 0 {
            return None;
        }
        Some(Self {
            cidr: Cidr::parse(address)?,
            port,
        })
    }

    /// Whether a connection to `address:port` is allowed.
    pub fn allows(self, address: Ipv4Addr, port: u16) -> bool {
        self.port == port && self.cidr.contains(address)
    }

    /// Whether this rule is inside `policy`.
    pub fn contained_by(self, policy: NetRule) -> bool {
        self.port == policy.port && policy.cidr.contains_cidr(self.cidr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cidr_and_port() {
        let rule = NetRule::parse("10.0.2.2:80").expect("rule");
        assert_eq!(rule.port, 80);
        assert_eq!(rule.cidr.prefix, 32);
        assert!(rule.allows(Ipv4Addr::new([10, 0, 2, 2]), 80));
        assert!(!rule.allows(Ipv4Addr::new([10, 0, 2, 2]), 81));
        assert!(!rule.allows(Ipv4Addr::new([10, 0, 2, 3]), 80));

        let subnet = NetRule::parse("10.0.2.0/24:443").expect("subnet");
        assert!(subnet.allows(Ipv4Addr::new([10, 0, 2, 99]), 443));
        assert!(!subnet.allows(Ipv4Addr::new([10, 0, 3, 1]), 443));
    }

    #[test]
    fn policy_containment_is_prefix_aware() {
        let policy = NetRule::parse("10.0.0.0/8:80").expect("policy");
        let requested = NetRule::parse("10.0.2.0/24:80").expect("requested");
        assert!(requested.contained_by(policy));
        assert!(!policy.contained_by(requested));
        assert!(!NetRule::parse("10.0.0.0/8:81")
            .expect("port")
            .contained_by(policy));
    }

    #[test]
    fn rejects_malformed_rules() {
        assert!(NetRule::parse("10.0.2.2").is_none());
        assert!(NetRule::parse("10.0.2.2:0").is_none());
        assert!(NetRule::parse("10.0.2.999:80").is_none());
        assert!(NetRule::parse("10.0.2.0/33:80").is_none());
    }
}
