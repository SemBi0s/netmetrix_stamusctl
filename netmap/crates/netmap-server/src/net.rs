//! IP encoding (everything is a `u128`, IPv4 mapped into `::ffff:0:0/96`),
//! CIDR matching, internal/external classification and network grouping.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use anyhow::{Context, Result, anyhow, bail};

pub fn ip_to_u128(ip: IpAddr) -> u128 {
    match ip {
        IpAddr::V4(v4) => v4.to_ipv6_mapped().to_bits(),
        IpAddr::V6(v6) => v6.to_bits(),
    }
}

fn is_mapped(v: u128) -> bool {
    v >> 32 == 0xffff
}

pub fn u128_to_ip(v: u128) -> IpAddr {
    if is_mapped(v) {
        IpAddr::V4(Ipv4Addr::from(v as u32))
    } else {
        IpAddr::V6(Ipv6Addr::from_bits(v))
    }
}

/// Parses expanded/compressed IPv6, IPv4 and IPv4-mapped IPv6 text.
pub fn parse_ip(s: &str) -> Option<u128> {
    s.trim().parse::<IpAddr>().ok().map(ip_to_u128)
}

/// Canonical text: dotted IPv4 (also for mapped), RFC 5952 IPv6.
pub fn ip_text(v: u128) -> String {
    u128_to_ip(v).to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    pub start: u128,
    pub end: u128,
    /// Prefix length in the 128-bit (v4-mapped) space.
    pub prefix_v6: u8,
}

fn mask(prefix_v6: u8) -> u128 {
    if prefix_v6 == 0 {
        0
    } else {
        u128::MAX << (128 - prefix_v6 as u32)
    }
}

impl Cidr {
    fn new(addr: u128, prefix_v6: u8) -> Cidr {
        let m = mask(prefix_v6);
        Cidr {
            start: addr & m,
            end: addr | !m,
            prefix_v6,
        }
    }

    pub fn parse(s: &str) -> Result<Cidr> {
        let s = s.trim();
        let (addr, len) = s
            .split_once('/')
            .ok_or_else(|| anyhow!("invalid CIDR {s:?}: missing prefix length"))?;
        let ip: IpAddr = addr
            .trim()
            .parse()
            .map_err(|_| anyhow!("invalid CIDR {s:?}: bad address"))?;
        let len: u8 = len
            .trim()
            .parse()
            .map_err(|_| anyhow!("invalid CIDR {s:?}: bad prefix length"))?;
        let prefix_v6 = match ip {
            IpAddr::V4(_) if len <= 32 => len + 96,
            IpAddr::V6(_) if len <= 128 => len,
            _ => bail!("invalid CIDR {s:?}: prefix length out of range"),
        };
        Ok(Cidr::new(ip_to_u128(ip), prefix_v6))
    }

    pub fn contains(&self, v: u128) -> bool {
        v >= self.start && v <= self.end
    }

    /// Canonical CIDR text (IPv4 prefix length expressed in 32-bit space).
    pub fn text(&self) -> String {
        let len = if is_mapped(self.start) && self.prefix_v6 >= 96 {
            self.prefix_v6 - 96
        } else {
            self.prefix_v6
        };
        format!("{}/{}", ip_text(self.start), len)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupKey {
    Named { name: String, cidr: String },
    Subnet(String),
    Internet,
}

impl GroupKey {
    pub fn id(&self) -> String {
        match self {
            GroupKey::Named { name, .. } => name.clone(),
            GroupKey::Subnet(c) => c.clone(),
            GroupKey::Internet => "internet".into(),
        }
    }

    pub fn label(&self) -> String {
        match self {
            GroupKey::Internet => "Internet".into(),
            other => other.id(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Networks {
    home: Vec<Cidr>,
    always: Vec<Cidr>,
    /// Sorted by descending prefix length (most specific first).
    names: Vec<(Cidr, String)>,
}

impl Networks {
    pub fn parse(homenet: &str, names: &str) -> Result<Networks> {
        let mut home = Vec::new();
        for part in homenet.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            home.push(Cidr::parse(part)?);
        }
        let mut named = Vec::new();
        for part in names.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (cidr, name) = part
                .split_once('=')
                .ok_or_else(|| anyhow!("invalid network entry {part:?}: expected CIDR=Name"))?;
            let name = name.trim();
            if name.is_empty() {
                bail!("invalid network entry {part:?}: empty name");
            }
            // `internet` is the id of the Internet group (`GroupKey::Internet`).
            if name.eq_ignore_ascii_case("internet") {
                bail!("invalid network entry {part:?}: \"internet\" is a reserved name");
            }
            let cidr = Cidr::parse(cidr).with_context(|| format!("in entry {part:?}"))?;
            named.push((cidr, name.to_string()));
        }
        named.sort_by(|a, b| b.0.prefix_v6.cmp(&a.0.prefix_v6));
        let always = ["127.0.0.0/8", "::1/128", "169.254.0.0/16", "fe80::/10"]
            .iter()
            .map(|c| Cidr::parse(c).expect("static CIDR"))
            .collect();
        Ok(Networks {
            home,
            always,
            names: named,
        })
    }

    /// Every range [`Networks::is_internal`] accepts (homenet, loopback,
    /// link-local), as inclusive integer bounds for SQL range predicates.
    pub fn internal_ranges(&self) -> Vec<(u128, u128)> {
        self.home
            .iter()
            .chain(&self.always)
            .map(|c| (c.start, c.end))
            .collect()
    }

    /// Named networks, most specific first (the order [`Networks::group_for`]
    /// tries them in).
    pub fn named(&self) -> &[(Cidr, String)] {
        &self.names
    }

    pub fn is_internal(&self, v: u128) -> bool {
        self.home.iter().chain(&self.always).any(|c| c.contains(v))
    }

    fn named_entry(&self, v: u128) -> Option<&(Cidr, String)> {
        self.names.iter().find(|(c, _)| c.contains(v))
    }

    pub fn name_for(&self, v: u128) -> Option<&str> {
        self.named_entry(v).map(|(_, n)| n.as_str())
    }

    pub fn group_for(&self, v: u128) -> GroupKey {
        if let Some((c, name)) = self.named_entry(v) {
            return GroupKey::Named {
                name: name.clone(),
                cidr: c.text(),
            };
        }
        if self.is_internal(v) {
            let prefix = if is_mapped(v) { 120 } else { 64 };
            return GroupKey::Subnet(Cidr::new(v, prefix).text());
        }
        GroupKey::Internet
    }
}
