//! Pure view-model of the Ports et protocoles dashboard: no web-sys, native tests.
//!
//! Heatmap scale: each cell is `ceil(sqrt(flows / max) * 7)` (1..=7, 0 when
//! empty), `max` being the busiest cell of the whole grid. A square root
//! keeps one very heavy port from flattening every other row into the palest
//! step, while ports stay comparable with one another (a per-row scale would
//! not). Steps 1..=7 map to the `nmx-green` ramp (see `style.css`).

use super::graphe_vm::encode_segment;
use super::host_vm::Cell;
use crate::i18n::{fmt_bytes, fmt_count, fmt_time_local};
use netmap_types::{PortHeatmap, PortStat, PortTalker, PortsKpis, ProtoStat};
use nmx_ds::Tone;
use std::fmt::Write;

pub const PORTS_LIMIT: u32 = 50;
pub const TALKERS_LIMIT: u32 = 20;
pub const HEATMAP_PATH: &str = "/ports/heatmap?limit=12";
pub const PROTO_ROWS: usize = 10;
/// Intensity steps above "empty".
pub const LEVELS: usize = 7;

pub fn ports_path(src: bool) -> String {
    format!(
        "/ports?by={}&limit={PORTS_LIMIT}",
        if src { "src" } else { "dst" }
    )
}

pub fn talkers_path(proto: &str, port: u16) -> String {
    format!(
        "/ports/{}/{port}/talkers?limit={TALKERS_LIMIT}",
        encode_segment(&proto.to_ascii_lowercase())
    )
}

/// Tabs id of the port side, and back.
pub fn tab_id(src: bool) -> &'static str {
    if src { "src" } else { "dst" }
}

pub fn tab_is_src(id: &str) -> bool {
    id == "src"
}

/// `pd` value of a port: lower-case protocol, slash, port.
pub fn pick_key(proto: &str, port: u16) -> String {
    format!("{}/{port}", proto.to_ascii_lowercase())
}

/// The port number, or "éphémère" for the grouped source-port row.
pub fn port_label(p: &PortStat) -> String {
    p.port.map_or_else(|| "éphémère".into(), |n| n.to_string())
}

pub fn service_label(p: &PortStat) -> String {
    if p.service.is_empty() {
        "—".into()
    } else {
        p.service.clone()
    }
}

/// `SMB (445/TCP)`, or `4444/TCP` without a service name.
pub fn port_title(proto: &str, port: u16, service: &str) -> String {
    let proto = proto.to_ascii_uppercase();
    if service.is_empty() || service.eq_ignore_ascii_case(&proto) {
        format!("{port}/{proto}")
    } else {
        format!("{service} ({port}/{proto})")
    }
}

pub const PORT_COLS: &[(&str, bool)] = &[
    ("Port", false),
    ("Protocole", false),
    ("Service", false),
    ("Flux", true),
    ("Octets", true),
    ("Clients", true),
    ("Serveurs", true),
    ("Statut", false),
];

pub fn port_rows(ports: &[PortStat], sel: Option<&(String, u16)>) -> Vec<Vec<Cell>> {
    ports
        .iter()
        .map(|p| {
            let first = match p.port {
                Some(n) => {
                    let on =
                        sel.is_some_and(|(sp, sn)| *sn == n && sp.eq_ignore_ascii_case(&p.proto));
                    Cell::Pick(pick_key(&p.proto, n), n.to_string(), on)
                }
                None => Cell::Mono(port_label(p)),
            };
            vec![
                first,
                Cell::Text(p.proto.clone()),
                Cell::Text(service_label(p)),
                Cell::Num(fmt_count(p.flows)),
                Cell::Num(fmt_bytes(p.bytes)),
                Cell::Num(fmt_count(p.clients)),
                Cell::Num(fmt_count(p.servers)),
                if p.is_new {
                    Cell::Badge(Tone::Info, "Nouveau".into(), false)
                } else {
                    Cell::Text(String::new())
                },
            ]
        })
        .collect()
}

pub const TALKER_COLS: &[(&str, bool)] = &[
    ("Client", false),
    ("Serveur", false),
    ("Octets", true),
    ("Flux", true),
    ("Dernière vue", false),
];

pub fn talker_rows(t: &[PortTalker]) -> Vec<Vec<Cell>> {
    let host = |ip: &str, label: &str| {
        Cell::Host(
            ip.to_string(),
            label.to_string(),
            (label != ip).then(|| ip.to_string()),
        )
    };
    t.iter()
        .map(|t| {
            vec![
                host(&t.client, &t.client_label),
                host(&t.server, &t.server_label),
                Cell::Num(fmt_bytes(t.bytes)),
                Cell::Num(fmt_count(t.flows)),
                Cell::Mono(fmt_time_local(t.last)),
            ]
        })
        .collect()
}

/// One horizontal bar of the "Protocoles" card.
#[derive(Clone, Debug, PartialEq)]
pub struct BarRow {
    pub name: String,
    /// CSS width, e.g. `72.5%`.
    pub width: String,
    pub value: String,
}

/// Bars of one layer, busiest first, scaled to the largest; a non-empty
/// protocol never gets less than 2 % so it stays visible.
pub fn bars(rows: &[ProtoStat], layer: &str, limit: usize) -> Vec<BarRow> {
    let mut r: Vec<&ProtoStat> = rows.iter().filter(|p| p.layer == layer).collect();
    r.sort_unstable_by(|a, b| b.flows.cmp(&a.flows).then_with(|| a.name.cmp(&b.name)));
    r.truncate(limit);
    let max = r.first().map_or(0, |p| p.flows);
    r.into_iter()
        .map(|p| {
            let pct = if max == 0 || p.flows == 0 {
                0.0
            } else {
                (p.flows as f64 / max as f64 * 100.0).max(2.0)
            };
            BarRow {
                name: p.name.clone(),
                width: format!("{pct:.1}%"),
                value: format!("{} flux · {}", fmt_count(p.flows), fmt_bytes(p.bytes)),
            }
        })
        .collect()
}

/// `(label, value, unit)` of the four KPI tiles; the TLS share has one
/// decimal and a French comma, and is kept within 0..=100.
pub fn kpi_text(k: &PortsKpis) -> [(&'static str, String, Option<&'static str>); 4] {
    let tls = if k.tls_share_pct.is_nan() {
        0.0
    } else {
        k.tls_share_pct.clamp(0.0, 100.0)
    };
    [
        ("Ports de destination", fmt_count(k.dst_ports), None),
        ("Protocoles applicatifs", fmt_count(k.app_protocols), None),
        ("Nouveaux ports", fmt_count(k.new_ports), None),
        (
            "Trafic chiffré (TLS)",
            format!("{tls:.1}").replace('.', ","),
            Some("%"),
        ),
    ]
}

/// Intensity step of a cell: 0 when empty, else 1..=7 on a square-root scale.
pub fn heat_level(v: u64, max: u64) -> u8 {
    if v == 0 || max == 0 {
        return 0;
    }
    let r = (v as f64 / max as f64).sqrt();
    ((r * LEVELS as f64).ceil() as u8).clamp(1, LEVELS as u8)
}

pub fn heat_max(h: &PortHeatmap) -> u64 {
    h.flows.iter().flatten().copied().max().unwrap_or(0)
}

/// `(rows, columns)` actually drawable: rows follow the shortest of the
/// labels and the data, columns the buckets.
pub fn heat_dims(h: &PortHeatmap) -> (usize, usize) {
    let rows = h.ports.len().min(h.flows.len());
    (rows, if rows == 0 { 0 } else { h.buckets.len() })
}

/// A cell is one unit square of the SVG viewBox `0 0 cols rows`.
pub fn cell_rect(row: usize, col: usize) -> (f32, f32, f32, f32) {
    (col as f32, row as f32, 1.0, 1.0)
}

/// SVG path data per intensity step 1..=7 (index 0..=6): consecutive cells of
/// a row with the same step are merged into one rectangle.
pub fn heat_paths(h: &PortHeatmap) -> [String; LEVELS] {
    let mut out: [String; LEVELS] = Default::default();
    let (rows, cols) = heat_dims(h);
    let max = heat_max(h);
    for (r, row) in h.flows.iter().take(rows).enumerate() {
        let mut c = 0;
        while c < cols {
            let l = heat_level(row.get(c).copied().unwrap_or(0), max);
            let mut e = c + 1;
            while e < cols && heat_level(row.get(e).copied().unwrap_or(0), max) == l {
                e += 1;
            }
            if l > 0 {
                let _ = write!(out[l as usize - 1], "M{c} {r}h{}v1h-{}z", e - c, e - c);
            }
            c = e;
        }
    }
    out
}

/// Cell under the pointer, from its position as a fraction of the grid box.
pub fn cell_at(fx: f32, fy: f32, rows: usize, cols: usize) -> Option<(usize, usize)> {
    if rows == 0 || cols == 0 || !(0.0..=1.0).contains(&fx) || !(0.0..=1.0).contains(&fy) {
        return None;
    }
    let c = ((fx * cols as f32) as usize).min(cols - 1);
    let r = ((fy * rows as f32) as usize).min(rows - 1);
    Some((r, c))
}

/// Keyboard walk over the grid (arrows, Home, End; Escape leaves).
pub fn step_cell(
    cur: Option<(usize, usize)>,
    key: &str,
    rows: usize,
    cols: usize,
) -> Option<(usize, usize)> {
    if rows == 0 || cols == 0 || key == "Escape" {
        return None;
    }
    let Some((r, c)) = cur else {
        return matches!(
            key,
            "ArrowLeft" | "ArrowRight" | "ArrowUp" | "ArrowDown" | "Home" | "End"
        )
        .then_some((0, 0));
    };
    let (r, c) = (r.min(rows - 1), c.min(cols - 1));
    Some(match key {
        "ArrowLeft" => (r, c.saturating_sub(1)),
        "ArrowRight" => (r, (c + 1).min(cols - 1)),
        "ArrowUp" => (r.saturating_sub(1), c),
        "ArrowDown" => ((r + 1).min(rows - 1), c),
        "Home" => (r, 0),
        "End" => (r, cols - 1),
        _ => (r, c),
    })
}

/// `SMB · 09/12/2026 10:04 · 9 flux`
pub fn tip_text(h: &PortHeatmap, row: usize, col: usize) -> Option<String> {
    let n = *h.flows.get(row)?.get(col)?;
    Some(format!(
        "{} · {} · {} flux",
        h.ports.get(row)?,
        fmt_time_local(*h.buckets.get(col)?),
        fmt_count(n)
    ))
}

pub fn legend_max(h: &PortHeatmap) -> String {
    format!(
        "{} flux par intervalle · échelle racine carrée",
        fmt_count(heat_max(h))
    )
}

fn fmt_step(s: u32) -> String {
    match s {
        s if s % 86_400 == 0 => format!("{} j", s / 86_400),
        s if s % 3_600 == 0 => format!("{} h", s / 3_600),
        s if s % 60 == 0 => format!("{} min", s / 60),
        s => format!("{s} s"),
    }
}

/// Spoken description of the grid.
pub fn heat_label(h: &PortHeatmap) -> String {
    let (r, c) = heat_dims(h);
    format!(
        "Activité par port : {r} ports sur {c} intervalles de {}.",
        fmt_step(h.step_secs)
    )
}

#[cfg(any(test, feature = "dev-gallery"))]
pub struct Fixture {
    pub kpis: PortsKpis,
    pub protos: Vec<ProtoStat>,
    pub ports: Vec<PortStat>,
    pub talkers: Vec<PortTalker>,
    pub heat: PortHeatmap,
}

/// Dev-gallery data: SMB heavy, a new port, DNS, an ephemeral row.
#[cfg(any(test, feature = "dev-gallery"))]
pub fn fixture() -> Fixture {
    use chrono::{Duration, TimeZone, Utc};
    let t0 = Utc.with_ymd_and_hms(2026, 12, 9, 9, 0, 0).unwrap();
    let port = |n: Option<u16>, proto: &str, svc: &str, f: u64, new: bool| PortStat {
        port: n,
        proto: proto.into(),
        service: svc.into(),
        flows: f,
        bytes: f * 4096,
        clients: 1 + f / 400,
        servers: 1 + f / 900,
        is_new: new,
    };
    let proto = |n: &str, l: &str, f: u64| ProtoStat {
        name: n.into(),
        layer: l.into(),
        flows: f,
        bytes: f * 3000,
        hosts: 3 + f / 500,
    };
    let ports = vec![
        port(Some(445), "TCP", "SMB", 4200, false),
        port(Some(443), "TCP", "HTTPS", 3100, false),
        port(Some(53), "UDP", "DNS", 2500, false),
        port(Some(4444), "TCP", "", 40, true),
        port(None, "TCP", "", 900, false),
    ];
    let t = |ip: &str, label: &str, bytes: u64, flows: u64| PortTalker {
        client: ip.into(),
        client_label: label.into(),
        server: "10.0.1.10".into(),
        server_label: "srv-fichiers".into(),
        bytes,
        flows,
        first: t0,
        last: t0 + Duration::minutes(50),
    };
    let rows = ["SMB", "HTTPS", "DNS", "4444"];
    Fixture {
        kpis: PortsKpis {
            dst_ports: 42,
            app_protocols: 7,
            new_ports: 1,
            tls_share_pct: 61.37,
        },
        protos: vec![
            proto("TCP", "transport", 7300),
            proto("UDP", "transport", 2600),
            proto("ICMP", "transport", 120),
            proto("tls", "application", 3100),
            proto("smb", "application", 4200),
            proto("dns", "application", 2500),
        ],
        ports,
        talkers: vec![
            t("10.0.1.42", "poste-42", 52_000_000, 310),
            t("10.0.1.43", "10.0.1.43", 9_000_000, 80),
        ],
        heat: PortHeatmap {
            step_secs: 60,
            ports: rows.iter().map(|s| s.to_string()).collect(),
            buckets: (0..60).map(|i| t0 + Duration::minutes(i)).collect(),
            flows: (0..rows.len())
                .map(|r| {
                    (0..60u64)
                        .map(|c| match r {
                            0 => 20 + (c * 7 % 40) * 5,
                            1 => 60 + c,
                            2 => (c * 13) % 90,
                            _ => u64::from(c > 40 && c < 44) * 3,
                        })
                        .collect()
                })
                .collect(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pages::host_vm::{Cell, html_table};
    use crate::state::ViewState;
    use chrono::{TimeZone, Utc};
    use netmap_types::{PortHeatmap, PortStat, PortTalker, PortsKpis, ProtoStat};

    fn ps(port: Option<u16>, proto: &str, service: &str, is_new: bool) -> PortStat {
        PortStat {
            port,
            proto: proto.into(),
            service: service.into(),
            flows: 10,
            bytes: 2048,
            clients: 3,
            servers: 1,
            is_new,
        }
    }

    #[test]
    fn api_paths() {
        assert_eq!(ports_path(false), "/ports?by=dst&limit=50");
        assert_eq!(ports_path(true), "/ports?by=src&limit=50");
        assert_eq!(talkers_path("TCP", 445), "/ports/tcp/445/talkers?limit=20");
        assert_eq!(
            talkers_path("IPv6-ICMP", 0),
            "/ports/ipv6-icmp/0/talkers?limit=20"
        );
        assert_eq!(
            talkers_path("a/b?c", 1),
            "/ports/a%2Fb%3Fc/1/talkers?limit=20",
            "never a raw separator in the path"
        );
        assert_eq!(HEATMAP_PATH, "/ports/heatmap?limit=12");
    }

    #[test]
    fn deep_link_side_and_tab_agree() {
        use crate::state::ViewState;
        for (q, tab) in [
            ("ps=src", "src"),
            ("", "dst"),
            ("ps=src&pd=tcp%2F445", "src"),
        ] {
            let st = ViewState::from_query(q);
            assert_eq!(tab_id(st.port_src), tab, "{q}");
            assert_eq!(tab_is_src(tab_id(st.port_src)), st.port_src);
        }
    }

    #[test]
    fn port_label_rules() {
        assert_eq!(port_label(&ps(Some(445), "TCP", "SMB", false)), "445");
        assert_eq!(port_label(&ps(None, "TCP", "", false)), "éphémère");
        assert_eq!(service_label(&ps(Some(4444), "TCP", "", true)), "—");
        assert_eq!(service_label(&ps(Some(53), "UDP", "DNS", false)), "DNS");
        assert_eq!(service_label(&ps(None, "UDP", "", false)), "—");
        assert_eq!(port_title("tcp", 445, "SMB"), "SMB (445/TCP)");
        assert_eq!(port_title("tcp", 4444, ""), "4444/TCP");
        assert_eq!(
            port_title("udp", 7, "UDP"),
            "7/UDP",
            "service = proto adds nothing"
        );
        assert_eq!(pick_key("TCP", 445), "tcp/445");
    }

    #[test]
    fn rows_pick_only_real_ports_and_flag_new() {
        let rows = port_rows(
            &[
                ps(Some(445), "TCP", "SMB", false),
                ps(Some(4444), "TCP", "", true),
                ps(None, "TCP", "", false),
            ],
            Some(&("tcp".to_string(), 445)),
        );
        assert_eq!(rows[0][0], Cell::Pick("tcp/445".into(), "445".into(), true));
        assert_eq!(
            rows[1][0],
            Cell::Pick("tcp/4444".into(), "4444".into(), false)
        );
        assert_eq!(rows[2][0], Cell::Mono("éphémère".into()), "no detail link");
        assert!(matches!(rows[1].last(), Some(Cell::Badge(_, t, _)) if t == "Nouveau"));
        assert!(matches!(rows[0].last(), Some(Cell::Text(t)) if t.is_empty()));
        assert_eq!(rows[0].len(), PORT_COLS.len());
        assert_eq!(rows[0][3], Cell::Num("10".into()));
        assert_eq!(rows[0][4], Cell::Num("2,00 Ko".into()));
    }

    #[test]
    fn pick_cell_is_escaped_and_hostile_ports_are_inert() {
        let st = ViewState::default();
        let rows = vec![vec![Cell::Pick(
            "tcp\"><img src=x onerror=alert(1)>/80".into(),
            "<script>alert(1)</script>".into(),
            true,
        )]];
        let h = html_table("tbl", &[("Port", false)], &rows, &st);
        assert!(!h.contains("<script") && !h.contains("<img"), "{h}");
        assert!(h.contains("&lt;script&gt;") && h.contains("&quot;&gt;&lt;img"));
        assert!(h.contains("aria-pressed=\"true\""));
        assert!(h.contains("<button type=\"button\" class=\"tbl__pick mono\" data-pd=\""));
        // Service names with markup stay text in the other cells.
        let rows = port_rows(&[ps(Some(80), "TCP", "<b>x</b>\"", false)], None);
        let h = html_table("tbl", PORT_COLS, &rows, &st);
        assert!(
            !h.contains("<b>") && h.contains("&lt;b&gt;x&lt;/b&gt;&quot;"),
            "{h}"
        );
    }

    fn talker(client: &str, label: &str) -> PortTalker {
        let t = Utc.with_ymd_and_hms(2026, 12, 9, 10, 0, 0).unwrap();
        PortTalker {
            client: client.into(),
            client_label: label.into(),
            server: "10.0.1.10".into(),
            server_label: "10.0.1.10".into(),
            bytes: 1024,
            flows: 5,
            first: t,
            last: t,
        }
    }

    #[test]
    fn talker_rows_link_canonical_hosts_only() {
        let rows = talker_rows(&[talker("10.0.1.42", "poste-42")]);
        assert_eq!(
            rows[0][0],
            Cell::Host(
                "10.0.1.42".into(),
                "poste-42".into(),
                Some("10.0.1.42".into())
            )
        );
        assert_eq!(
            rows[0][1],
            Cell::Host("10.0.1.10".into(), "10.0.1.10".into(), None),
            "no second line when the label is the address"
        );
        assert_eq!(rows[0].len(), TALKER_COLS.len());
        let st = ViewState::default();
        let bad = talker_rows(&[talker("\"><script>", "<script>")]);
        let h = html_table("tbl", TALKER_COLS, &bad, &st);
        assert!(
            !h.contains("<script") && !h.contains("data-ip=\"\"><"),
            "{h}"
        );
        assert!(
            !h.contains("href=\"/netmap/hotes/%22"),
            "not a host: no link: {h}"
        );
        let ok = html_table("tbl", TALKER_COLS, &rows, &st);
        assert!(ok.contains(r#"href="/netmap/hotes/10.0.1.42" data-ip="10.0.1.42""#));
    }

    fn pr(name: &str, layer: &str, flows: u64) -> ProtoStat {
        ProtoStat {
            name: name.into(),
            layer: layer.into(),
            flows,
            bytes: flows * 1024,
            hosts: 2,
        }
    }

    #[test]
    fn bar_widths_scale_to_the_largest_and_keep_small_visible() {
        let rows = [
            pr("UDP", "transport", 250),
            pr("TCP", "transport", 1000),
            pr("tls", "application", 5),
            pr("ICMP", "transport", 1),
            pr("none", "transport", 0),
        ];
        let b = bars(&rows, "transport", 10);
        let got: Vec<_> = b
            .iter()
            .map(|r| (r.name.as_str(), r.width.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("TCP", "100.0%"),
                ("UDP", "25.0%"),
                ("ICMP", "2.0%"),
                ("none", "0.0%")
            ]
        );
        assert_eq!(b[0].value, "1\u{202f}000 flux · 1000,00 Ko");
        assert_eq!(bars(&rows, "application", 10).len(), 1);
        assert_eq!(bars(&rows, "transport", 2).len(), 2, "capped");
        assert!(bars(&[], "transport", 5).is_empty());
        let zero = bars(&[pr("x", "transport", 0)], "transport", 5);
        assert_eq!(zero[0].width, "0.0%");
    }

    #[test]
    fn kpi_text_uses_french_formats() {
        let k = |p: f64| PortsKpis {
            dst_ports: 18420,
            app_protocols: 7,
            new_ports: 0,
            tls_share_pct: p,
        };
        let t = kpi_text(&k(42.54));
        assert_eq!(
            t[0],
            ("Ports de destination", "18\u{202f}420".to_string(), None)
        );
        assert_eq!(t[1].1, "7");
        assert_eq!(t[2], ("Nouveaux ports", "0".to_string(), None));
        assert_eq!(
            t[3],
            ("Trafic chiffré (TLS)", "42,5".to_string(), Some("%"))
        );
        assert_eq!(kpi_text(&k(0.0))[3].1, "0,0");
        assert_eq!(kpi_text(&k(100.0))[3].1, "100,0");
        assert_eq!(kpi_text(&k(f64::NAN))[3].1, "0,0");
        assert_eq!(kpi_text(&k(130.0))[3].1, "100,0");
        assert_eq!(kpi_text(&k(-3.0))[3].1, "0,0");
    }

    #[test]
    fn heat_level_is_sqrt_scaled_over_seven_steps() {
        assert_eq!(heat_level(0, 100), 0);
        assert_eq!(heat_level(5, 0), 0);
        assert_eq!(heat_level(1, 100), 1, "any traffic is visible");
        assert_eq!(heat_level(100, 100), 7);
        assert_eq!(heat_level(25, 100), 4);
        assert_eq!(heat_level(50, 100), 5);
        // One heavy port: a linear scale would flatten 1 000 into step 1.
        assert!(heat_level(1_000, 10_000) >= 3);
        let mut last = 0;
        for v in 0..=500 {
            let l = heat_level(v, 500);
            assert!(l >= last && l <= 7, "{v}");
            last = l;
        }
        assert_eq!(heat_level(u64::MAX, u64::MAX), 7);
    }

    fn heat() -> PortHeatmap {
        let t = Utc.with_ymd_and_hms(2026, 12, 9, 10, 0, 0).unwrap();
        PortHeatmap {
            step_secs: 60,
            ports: vec!["SMB".into(), "DNS".into()],
            buckets: (0..5).map(|i| t + chrono::Duration::minutes(i)).collect(),
            flows: vec![vec![0, 5, 5, 0, 9], vec![9, 9, 0, 0, 1]],
        }
    }

    #[test]
    fn heat_geometry_merges_runs_per_level() {
        let h = heat();
        assert_eq!(heat_max(&h), 9);
        assert_eq!(heat_dims(&h), (2, 5));
        let p = heat_paths(&h);
        // level(5, 9) = ceil(sqrt(5/9) * 7) = 6, level(9, 9) = 7, level(1, 9) = 3
        assert_eq!(p[5], "M1 0h2v1h-2z");
        assert_eq!(p[6], "M4 0h1v1h-1zM0 1h2v1h-2z");
        assert_eq!(p[2], "M4 1h1v1h-1z");
        for l in [0, 1, 3, 4] {
            assert_eq!(p[l], "", "level {}", l + 1);
        }
        assert_eq!(cell_rect(1, 4), (4.0, 1.0, 1.0, 1.0));
    }

    #[test]
    fn heat_ragged_and_empty_inputs_do_not_panic() {
        let mut h = heat();
        h.flows[1].truncate(2);
        assert_eq!(heat_dims(&h), (2, 5));
        assert!(heat_paths(&h).iter().all(|p| !p.contains("NaN")));
        h.flows.pop();
        assert_eq!(
            heat_dims(&h),
            (1, 5),
            "rows follow the shortest of ports/flows"
        );
        let e = PortHeatmap {
            step_secs: 60,
            ports: vec![],
            buckets: vec![],
            flows: vec![],
        };
        assert_eq!(heat_dims(&e), (0, 0));
        assert_eq!(cell_at(0.5, 0.5, 0, 0), None);
        assert!(heat_paths(&e).iter().all(String::is_empty));
        assert_eq!(heat_max(&e), 0);
    }

    #[test]
    fn hit_test_maps_fractions_to_cells() {
        assert_eq!(cell_at(0.0, 0.0, 2, 5), Some((0, 0)));
        assert_eq!(cell_at(0.39, 0.49, 2, 5), Some((0, 1)));
        assert_eq!(cell_at(0.41, 0.51, 2, 5), Some((1, 2)));
        assert_eq!(
            cell_at(1.0, 1.0, 2, 5),
            Some((1, 4)),
            "far edge belongs to the last cell"
        );
        assert_eq!(cell_at(-0.01, 0.5, 2, 5), None);
        assert_eq!(cell_at(0.5, 1.01, 2, 5), None);
        assert_eq!(cell_at(f32::NAN, 0.5, 2, 5), None);
    }

    #[test]
    fn keyboard_walks_the_grid_and_stays_inside() {
        let s = |c, k| step_cell(c, k, 2, 5);
        assert_eq!(s(None, "ArrowRight"), Some((0, 0)));
        assert_eq!(s(Some((0, 0)), "ArrowRight"), Some((0, 1)));
        assert_eq!(s(Some((0, 4)), "ArrowRight"), Some((0, 4)));
        assert_eq!(s(Some((0, 0)), "ArrowLeft"), Some((0, 0)));
        assert_eq!(s(Some((0, 2)), "ArrowDown"), Some((1, 2)));
        assert_eq!(s(Some((1, 2)), "ArrowDown"), Some((1, 2)));
        assert_eq!(s(Some((1, 2)), "ArrowUp"), Some((0, 2)));
        assert_eq!(s(Some((1, 2)), "Home"), Some((1, 0)));
        assert_eq!(s(Some((1, 2)), "End"), Some((1, 4)));
        assert_eq!(s(Some((1, 2)), "Escape"), None);
        assert_eq!(s(Some((1, 2)), "a"), Some((1, 2)));
        assert_eq!(
            step_cell(Some((9, 9)), "ArrowLeft", 2, 5),
            Some((1, 3)),
            "stale index is clamped"
        );
        assert_eq!(step_cell(None, "ArrowDown", 0, 0), None);
    }

    #[test]
    fn tooltip_gives_port_time_and_flow_count() {
        let h = heat();
        let t = tip_text(&h, 0, 4).unwrap();
        assert!(t.starts_with("SMB · "), "{t}");
        assert!(t.contains("09/12/2026 10:04"), "{t}");
        assert!(t.ends_with(" · 9 flux"), "{t}");
        assert!(tip_text(&h, 0, 1).unwrap().ends_with(" · 5 flux"));
        assert!(tip_text(&h, 0, 0).unwrap().ends_with(" · 0 flux"));
        assert_eq!(tip_text(&h, 2, 0), None);
        assert_eq!(tip_text(&h, 0, 5), None);
        assert_eq!(
            legend_max(&h),
            "9 flux par intervalle · échelle racine carrée"
        );
        assert_eq!(
            heat_label(&h),
            "Activité par port : 2 ports sur 5 intervalles de 1 min."
        );
    }
}
