//! French number and time formatting.

use chrono::{DateTime, Utc};

const THIN: char = '\u{202f}';

/// `1_847_000_000` -> `"1,72 Go"`; binary units, French decimal comma.
pub fn fmt_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["o", "Ko", "Mo", "Go", "To"];
    if n < 1024 {
        return format!("{n} o");
    }
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.2}").replace('.', ",") + " " + UNITS[u]
}

/// `18420` -> `"18 420"` (narrow no-break space groups).
pub fn fmt_count(n: u64) -> String {
    let s = n.to_string();
    let len = s.len();
    let mut out = String::with_capacity(len + len / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(THIN);
        }
        out.push(c);
    }
    out
}

/// Browser-local `(day, month, year, hour, minute, second)` (UTC outside a browser).
pub(crate) fn local_parts(t: DateTime<Utc>) -> (u32, u32, i32, u32, u32, u32) {
    use chrono::{Datelike, Timelike};
    #[cfg(target_arch = "wasm32")]
    let t = t.with_timezone(&chrono::Local);
    (
        t.day(),
        t.month(),
        t.year(),
        t.hour(),
        t.minute(),
        t.second(),
    )
}

/// Browser-local `dd/mm/yyyy HH:MM` (UTC when not running in a browser).
pub fn fmt_time_local(t: DateTime<Utc>) -> String {
    let (d, m, y, h, mi, _) = local_parts(t);
    format!("{d:02}/{m:02}/{y} {h:02}:{mi:02}")
}

/// Browser-local `dd/mm HH:MM:SS`, for flow rows.
pub fn fmt_time_local_secs(t: DateTime<Utc>) -> String {
    let (d, m, _, h, mi, s) = local_parts(t);
    format!("{d:02}/{m:02} {h:02}:{mi:02}:{s:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmt_bytes_french() {
        assert_eq!(fmt_bytes(1_847_000_000), "1,72 Go");
        assert_eq!(fmt_bytes(0), "0 o");
        assert_eq!(fmt_bytes(1024), "1,00 Ko");
    }

    #[test]
    fn fmt_count_groups() {
        assert_eq!(fmt_count(18420), "18\u{202f}420");
        assert_eq!(fmt_count(7), "7");
    }

    #[test]
    fn secs_time_has_seconds() {
        use chrono::TimeZone;
        let t = Utc.with_ymd_and_hms(2026, 12, 9, 10, 5, 7).unwrap();
        assert_eq!(fmt_time_local_secs(t), "09/12 10:05:07");
    }
}
