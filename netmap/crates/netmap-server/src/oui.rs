//! MAC address vendor lookup from the IEEE MA-L registry (public data).
//!
//! The production table is optional: when `crates/netmap-server/data/oui.csv`
//! (the IEEE file from <https://standards-oui.ieee.org/oui/oui.csv>) exists at
//! build time, `build.rs` keeps only the assignment and organization columns,
//! compresses them with zstd and embeds them. Without it the embedded table is
//! empty and [`vendor_for`] always returns `None`.

use std::sync::OnceLock;

mod ieee;

/// Embedded `HEX,Organization\n` lines, sorted, zstd-compressed (may be empty).
static EMBEDDED: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/oui.csv.zst"));

/// Sorted `(24-bit OUI, organization)` table.
#[derive(Debug, Default, Clone)]
pub struct OuiTable {
    entries: Vec<(u32, Box<str>)>,
}

impl OuiTable {
    /// Builds a table from IEEE MA-L CSV text
    /// (`Registry,Assignment,Organization Name,Organization Address`).
    pub fn from_csv(text: &str) -> OuiTable {
        OuiTable {
            entries: ieee::parse_ieee_csv(text)
                .into_iter()
                .map(|(k, v)| (k, v.into_boxed_str()))
                .collect(),
        }
    }

    /// Decodes the compact embedded format produced by `build.rs`.
    fn from_embedded(bytes: &[u8]) -> OuiTable {
        if bytes.is_empty() {
            return OuiTable::default();
        }
        let Ok(raw) = zstd::decode_all(bytes) else {
            return OuiTable::default();
        };
        let text = String::from_utf8_lossy(&raw);
        let entries = text
            .lines()
            .filter_map(|l| {
                let (hex, name) = l.split_once(',')?;
                Some((u32::from_str_radix(hex, 16).ok()?, name.into()))
            })
            .collect();
        OuiTable { entries }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Organization owning the MAC's 24-bit prefix. Accepts `:`/`-`/`.`
    /// separators or none; `None` for malformed input or unknown prefixes.
    pub fn lookup(&self, mac: &str) -> Option<&str> {
        let key = oui_of(mac)?;
        self.entries
            .binary_search_by_key(&key, |e| e.0)
            .ok()
            .map(|i| &*self.entries[i].1)
    }
}

/// The 24-bit prefix of a MAC address written with or without separators.
fn oui_of(mac: &str) -> Option<u32> {
    let mut v = 0u32;
    let mut n = 0;
    for c in mac.chars() {
        if matches!(c, ':' | '-' | '.') {
            continue;
        }
        v = (v << 4) | c.to_digit(16)?;
        n += 1;
        if n == 6 {
            return Some(v);
        }
    }
    None
}

/// The embedded registry, decompressed on first use.
pub fn table() -> &'static OuiTable {
    static TABLE: OnceLock<OuiTable> = OnceLock::new();
    TABLE.get_or_init(|| OuiTable::from_embedded(EMBEDDED))
}

/// Vendor of `mac` from the embedded IEEE registry.
pub fn vendor_for(mac: &str) -> Option<&'static str> {
    table().lookup(mac)
}
