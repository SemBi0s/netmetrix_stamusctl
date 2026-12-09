use netmap_layout::sankey::{SankeyLayout, layout};

const EPS: f32 = 1e-3;

fn p(src: &str, svc: &str, dst: &str, value: f64) -> (String, String, String, f64) {
    (src.into(), svc.into(), dst.into(), value)
}

fn sample() -> Vec<(String, String, String, f64)> {
    vec![
        p("10.0.0.1", "tls/443", "1.1.1.1", 500.0),
        p("10.0.0.1", "dns/53", "8.8.8.8", 20.0),
        p("10.0.0.2", "tls/443", "1.1.1.1", 300.0),
        p("10.0.0.2", "tls/443", "9.9.9.9", 150.0),
        p("10.0.0.3", "http/80", "9.9.9.9", 80.0),
        p("10.0.0.3", "dns/53", "8.8.8.8", 5.0),
        p("10.0.0.4", "ssh/22", "10.0.0.1", 1000.0),
        // Duplicate path: must merge with the first one.
        p("10.0.0.1", "tls/443", "1.1.1.1", 50.0),
    ]
}

fn sankey() -> SankeyLayout {
    layout(&sample(), 400.0, 8.0)
}

#[test]
fn heights_conserve_value() {
    let s = sankey();
    assert_eq!(s.columns[1].len(), 4);
    for (i, node) in s.columns[1].iter().enumerate() {
        let height = node.y1 - node.y0;
        let incoming: f32 = s
            .links
            .iter()
            .filter(|l| l.col == 0 && l.to == i)
            .map(|l| l.width)
            .sum();
        let outgoing: f32 = s
            .links
            .iter()
            .filter(|l| l.col == 1 && l.from == i)
            .map(|l| l.width)
            .sum();
        assert!(
            (height - incoming).abs() < EPS,
            "{}: {height} vs in {incoming}",
            node.id
        );
        assert!(
            (height - outgoing).abs() < EPS,
            "{}: {height} vs out {outgoing}",
            node.id
        );
    }
    // Side columns too: sources = outgoing, destinations = incoming.
    for (i, node) in s.columns[0].iter().enumerate() {
        let out: f32 = s
            .links
            .iter()
            .filter(|l| l.col == 0 && l.from == i)
            .map(|l| l.width)
            .sum();
        assert!((node.y1 - node.y0 - out).abs() < EPS);
    }
    for (i, node) in s.columns[2].iter().enumerate() {
        let inc: f32 = s
            .links
            .iter()
            .filter(|l| l.col == 1 && l.to == i)
            .map(|l| l.width)
            .sum();
        assert!((node.y1 - node.y0 - inc).abs() < EPS);
    }
}

#[test]
fn link_widths_proportional_to_value() {
    let s = sankey();
    let tls = s.columns[1].iter().position(|n| n.id == "tls/443").unwrap();
    let dns = s.columns[1].iter().position(|n| n.id == "dns/53").unwrap();
    let height = |i: usize| s.columns[1][i].y1 - s.columns[1][i].y0;
    // tls/443 carries 1000, dns/53 carries 25.
    assert_eq!(s.columns[1][tls].value, 1000.0);
    assert_eq!(s.columns[1][dns].value, 25.0);
    assert!((height(tls) / height(dns) - 40.0).abs() < 1e-3);
    // Merged duplicate: 10.0.0.1 → tls/443 is a single link of value 550.
    let src = s.columns[0]
        .iter()
        .position(|n| n.id == "10.0.0.1")
        .unwrap();
    let merged: Vec<_> = s
        .links
        .iter()
        .filter(|l| l.col == 0 && l.from == src && l.to == tls)
        .collect();
    assert_eq!(merged.len(), 1);
    assert!((merged[0].width / height(dns) - 22.0).abs() < 1e-3);
}

#[test]
fn no_overlap_within_column() {
    let s = sankey();
    for col in &s.columns {
        for pair in col.windows(2) {
            assert!(pair[0].y0 <= pair[0].y1);
            assert!(
                pair[0].y1 <= pair[1].y0 + EPS,
                "{} overlaps {}",
                pair[0].id,
                pair[1].id
            );
        }
    }
    // Links leaving / entering a node stay inside it and do not overlap.
    for (col, side) in [(0u8, 0usize), (1, 1)] {
        for (i, node) in s.columns[side].iter().enumerate() {
            let mut bands: Vec<(f32, f32)> = s
                .links
                .iter()
                .filter(|l| l.col == col && l.from == i)
                .map(|l| (l.y_from - l.width / 2.0, l.y_from + l.width / 2.0))
                .collect();
            bands.sort_by(|a, b| a.0.total_cmp(&b.0));
            for b in &bands {
                assert!(b.0 >= node.y0 - EPS && b.1 <= node.y1 + EPS);
            }
            for w in bands.windows(2) {
                assert!(w[0].1 <= w[1].0 + EPS);
            }
        }
    }
}

#[test]
fn sorted_desc() {
    let s = sankey();
    for col in &s.columns {
        assert!(!col.is_empty());
        for pair in col.windows(2) {
            assert!(
                pair[0].value >= pair[1].value,
                "{} before {}",
                pair[0].id,
                pair[1].id
            );
            assert!(pair[0].y0 < pair[1].y0, "drawn order follows value order");
        }
    }
    assert_eq!(s.columns[0][0].id, "10.0.0.4");
    assert_eq!(s.columns[1][0].id, "ssh/22");
    // 10.0.0.1 receives 1000 (ssh), 1.1.1.1 receives 850 (tls).
    assert_eq!(s.columns[2][0].id, "10.0.0.1");
    assert_eq!(s.columns[2][1].id, "1.1.1.1");
}

#[test]
fn fits_height() {
    for (height, gap) in [(400.0, 8.0), (100.0, 30.0), (10.0, 50.0), (0.0, 8.0)] {
        let s = layout(&sample(), height, gap);
        for col in &s.columns {
            for node in col {
                assert!(
                    node.y0 >= -EPS && node.y1 <= height + EPS,
                    "{node:?} in {height}"
                );
            }
        }
        for l in &s.links {
            assert!(l.width >= 0.0 && l.width.is_finite());
        }
    }
}

#[test]
fn degenerate_input() {
    let empty = layout(&[], 300.0, 8.0);
    assert!(empty.columns.iter().all(|c| c.is_empty()));
    assert!(empty.links.is_empty());

    // Non-positive and non-finite values are dropped.
    let s = layout(
        &[
            p("a", "s", "b", 0.0),
            p("a", "s", "b", -3.0),
            p("a", "s", "b", f64::NAN),
            p("c", "s", "d", 10.0),
        ],
        300.0,
        8.0,
    );
    assert_eq!(s.columns[0].len(), 1);
    assert_eq!(s.columns[0][0].id, "c");
    assert_eq!(s.links.len(), 2);
}
