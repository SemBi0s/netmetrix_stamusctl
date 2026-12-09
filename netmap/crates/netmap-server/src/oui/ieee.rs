//! Parser for the IEEE MA-L registry CSV (`oui.csv`). Shared with `build.rs`,
//! so it depends on `std` only.

/// Parses `Registry,Assignment,Organization Name,Organization Address` rows
/// (RFC 4180 quoting) into `(24-bit prefix, organization)`, sorted by prefix.
/// Rows whose assignment is not 6 hex digits (e.g. the header) are skipped.
pub fn parse_ieee_csv(text: &str) -> Vec<(u32, String)> {
    let mut out: Vec<(u32, String)> = records(text)
        .into_iter()
        .filter_map(|rec| {
            let hex = rec.get(1)?.trim();
            let name = rec.get(2)?.trim();
            if hex.len() != 6 || name.is_empty() {
                return None;
            }
            Some((u32::from_str_radix(hex, 16).ok()?, name.to_owned()))
        })
        .collect();
    out.sort_by_key(|e| e.0);
    out.dedup_by_key(|e| e.0);
    out
}

/// Splits CSV text into records of fields. Quoted fields may contain commas,
/// doubled quotes and newlines.
fn records(text: &str) -> Vec<Vec<String>> {
    let mut recs = Vec::new();
    let mut rec = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match (quoted, c) {
            (true, '"') if chars.peek() == Some(&'"') => {
                chars.next();
                field.push('"');
            }
            (true, '"') => quoted = false,
            (true, c) => field.push(c),
            (false, '"') => quoted = true,
            (false, ',') => rec.push(std::mem::take(&mut field)),
            (false, '\r') => {}
            (false, '\n') => {
                rec.push(std::mem::take(&mut field));
                recs.push(std::mem::take(&mut rec));
            }
            (false, c) => field.push(c),
        }
    }
    if !field.is_empty() || !rec.is_empty() {
        rec.push(field);
        recs.push(rec);
    }
    recs
}
