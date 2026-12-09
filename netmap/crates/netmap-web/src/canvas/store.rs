//! Saved node positions in `localStorage["netmap:pos:<cache_key>"]`, so the
//! map does not jump between visits. A small index keeps the most recently
//! used keys and evicts the rest (2 000 nodes ≈ 60 KB per key).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const KEY_PREFIX: &str = "netmap:pos:";
pub const INDEX_KEY: &str = "netmap:pos-index";
/// Saved layouts kept at most (older ones are removed).
pub const MAX_SAVED: usize = 16;
const VERSION: u8 = 1;

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Saved {
    pub v: u8,
    /// Position per node id, rounded to 0.1 world unit.
    pub pos: HashMap<String, [f32; 2]>,
    /// Ids the user dragged (kept in place).
    #[serde(default)]
    pub fixed: Vec<String>,
}

pub fn storage_key(cache_key: &str) -> String {
    format!("{KEY_PREFIX}{cache_key}")
}

/// Serialises positions (non-finite ones are skipped).
pub fn encode<'a>(
    pos: impl Iterator<Item = (&'a str, f32, f32)>,
    fixed: impl Iterator<Item = &'a str>,
) -> String {
    let round = |v: f32| (v * 10.0).round() / 10.0;
    let saved = Saved {
        v: VERSION,
        pos: pos
            .filter(|(_, x, y)| x.is_finite() && y.is_finite())
            .map(|(id, x, y)| (id.to_string(), [round(x), round(y)]))
            .collect(),
        fixed: fixed.map(str::to_string).collect(),
    };
    serde_json::to_string(&saved).unwrap_or_default()
}

/// Parses a saved layout; `None` if malformed or from another version.
pub fn decode(s: &str) -> Option<Saved> {
    serde_json::from_str::<Saved>(s)
        .ok()
        .filter(|saved| saved.v == VERSION)
}

/// Moves `key` to the front of the JSON index `index` (missing or malformed
/// index = empty). Returns the new index and the keys to remove.
pub fn touch_index(index: Option<&str>, key: &str) -> (String, Vec<String>) {
    let mut keys: Vec<String> = index
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    keys.retain(|k| k != key);
    keys.insert(0, key.to_string());
    let evicted = if keys.len() > MAX_SAVED {
        keys.split_off(MAX_SAVED)
    } else {
        Vec::new()
    };
    (serde_json::to_string(&keys).unwrap_or_default(), evicted)
}

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

/// Loads the saved layout for `cache_key`.
pub fn load(cache_key: &str) -> Option<Saved> {
    let s = storage()?
        .get_item(&storage_key(cache_key))
        .ok()
        .flatten()?;
    decode(&s)
}

/// Saves `json` for `cache_key` and evicts the least recently saved keys.
/// Storage errors (quota, private mode) are ignored: the cache is optional.
pub fn save(cache_key: &str, json: &str) {
    let Some(st) = storage() else { return };
    let key = storage_key(cache_key);
    let index = st.get_item(INDEX_KEY).ok().flatten();
    let (index, evict) = touch_index(index.as_deref(), &key);
    for k in evict {
        let _ = st.remove_item(&k);
    }
    let _ = st.set_item(INDEX_KEY, &index);
    let _ = st.set_item(&key, json);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_rounds_and_skips_non_finite() {
        let pos = [
            ("a", 1.26f32, -3.0f32),
            ("b", f32::NAN, 0.0),
            ("fe80::1", 1234.5, 99.94),
        ];
        let json = encode(pos.iter().copied(), ["a"].into_iter());
        let s = decode(&json).unwrap();
        assert_eq!(s.pos.len(), 2);
        assert_eq!(s.pos["a"], [1.3, -3.0]);
        assert_eq!(s.pos["fe80::1"], [1234.5, 99.9]);
        assert_eq!(s.fixed, vec!["a".to_string()]);
        assert!(json.len() < 80, "compact: {json}");
    }

    #[test]
    fn decode_rejects_garbage_and_other_versions() {
        assert_eq!(decode("not json"), None);
        assert_eq!(decode(r#"{"v":2,"pos":{}}"#), None);
        assert_eq!(decode(r#"{"v":1,"pos":{"a":[1,"x"]}}"#), None);
        let ok = decode(r#"{"v":1,"pos":{"a":[1,2]}}"#).unwrap();
        assert!(ok.fixed.is_empty());
    }

    #[test]
    fn index_is_most_recent_first_and_bounded() {
        let (idx, ev) = touch_index(None, "k0");
        assert!(ev.is_empty());
        let mut idx = idx;
        for i in 1..MAX_SAVED {
            let (next, ev) = touch_index(Some(&idx), &format!("k{i}"));
            assert!(ev.is_empty());
            idx = next;
        }
        // Re-touching an existing key moves it to the front, no eviction.
        let (idx, ev) = touch_index(Some(&idx), "k0");
        assert!(ev.is_empty());
        let list: Vec<String> = serde_json::from_str(&idx).unwrap();
        assert_eq!(list[0], "k0");
        assert_eq!(list.len(), MAX_SAVED);
        // One more evicts the oldest (k1).
        let (idx, ev) = touch_index(Some(&idx), "new");
        assert_eq!(ev, vec!["k1".to_string()]);
        let list: Vec<String> = serde_json::from_str(&idx).unwrap();
        assert_eq!(list.len(), MAX_SAVED);
        assert_eq!(list[0], "new");
        // Malformed index is treated as empty.
        let (idx, ev) = touch_index(Some("{oops"), "x");
        assert!(ev.is_empty());
        assert_eq!(idx, r#"["x"]"#);
    }

    #[test]
    fn storage_key_format() {
        assert_eq!(storage_key("live|1h"), "netmap:pos:live|1h");
    }
}
