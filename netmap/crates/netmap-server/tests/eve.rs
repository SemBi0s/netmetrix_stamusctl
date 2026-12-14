use netmap_server::eve::*;
use netmap_server::net::parse_ip;

fn fx(name: &str) -> Vec<u8> {
    let p = format!("{}/tests/fixtures/{name}.jsonl", env!("CARGO_MANIFEST_DIR"));
    std::fs::read(p).unwrap()
}

fn parse(name: &str) -> Event {
    parse_line(&fx(name), "suricata").unwrap().unwrap()
}

fn ip(s: &str) -> u128 {
    parse_ip(s).unwrap()
}

fn t(s: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(s).unwrap().into()
}

#[test]
fn flow_fields_parsed() {
    let Event::Flow(f) = parse("flow") else {
        panic!("not a flow")
    };
    assert_eq!(f.dataset, "live");
    assert_eq!(f.ts, t("2026-12-08T18:42:32.878756Z"));
    assert_eq!(f.ts_start, t("2026-12-08T18:41:29.275712Z"));
    assert_eq!(f.ts_end, t("2026-12-08T18:41:29.288028Z"));
    assert_eq!(f.src_ip, ip("192.0.2.14"));
    assert_eq!(f.dst_ip, ip("192.0.2.2"));
    assert_eq!(f.flow_id, Some(339749668511882));
    assert_eq!(f.src_port, Some(24161));
    assert_eq!(f.dst_port, Some(443));
    assert_eq!(f.proto, "TCP");
    assert_eq!(f.app_proto.as_deref(), Some("tls"));
    assert_eq!((f.pkts_ts, f.pkts_tc), (11, 7));
    assert_eq!((f.bytes_ts, f.bytes_tc), (2613, 1971));
    assert_eq!(f.state.as_deref(), Some("closed"));
    assert_eq!(f.reason.as_deref(), Some("timeout"));
    assert!(!f.alerted);
    assert_eq!(
        f.community_id.as_deref(),
        Some("1:eUQAmS0r9pcc+BLRfM3mIfMqMco=")
    );
    assert_eq!(f.src_mac.as_deref(), Some("02:00:5e:00:53:14"));
    assert_eq!(f.dst_mac.as_deref(), Some("02:00:5e:00:53:02"));
}

#[test]
fn icmp_flow_has_no_ports() {
    let Event::Flow(f) = parse("flow_icmp") else {
        panic!()
    };
    assert_eq!(f.src_port, None);
    assert_eq!(f.dst_port, None);
    assert_eq!(f.proto, "IPv6-ICMP");
    assert_eq!(f.app_proto, None);
    assert_eq!(f.src_ip, ip("2001:db8::200:ff:fe00:100"));
}

#[test]
fn replay_dataset_from_host() {
    let e = parse("replay_flow");
    assert_eq!(e.dataset(), "eternalblue.pcap");
    assert_eq!(e.ts(), t("2017-04-16T17:22:49.379993Z"));
    // a replay host equal to the live sensor name is "live"
    let line = String::from_utf8(fx("replay_flow")).unwrap();
    let e = parse_line(line.as_bytes(), "eternalblue.pcap")
        .unwrap()
        .unwrap();
    assert_eq!(e.dataset(), "live");
}

#[test]
fn missing_host_is_live() {
    let line = String::from_utf8(fx("flow"))
        .unwrap()
        .replace(",\"host\":\"suricata\"", "");
    let e = parse_line(line.as_bytes(), "suricata").unwrap().unwrap();
    assert_eq!(e.dataset(), "live");
}

#[test]
fn dns_answers_extracted() {
    let Event::Dns(d) = parse("dns") else {
        panic!()
    };
    assert_eq!(d.dataset, "live");
    assert_eq!(d.rrname, "www.example.org");
    assert_eq!(d.rrtype.as_deref(), Some("A"));
    assert_eq!(d.rcode.as_deref(), Some("NOERROR"));
    assert_eq!(d.answers, vec!["edge.example.org", "198.51.100.7"]);
    assert_eq!(d.src_ip, ip("192.0.2.2"));
    assert_eq!(d.flow_id, Some(591607608666106));
}

#[test]
fn dns_grouped_format_and_query() {
    let line = br#"{"timestamp":"2026-12-08T18:40:50.530992+0000","event_type":"dns","src_ip":"192.0.2.2","dest_ip":"192.0.2.1","dns":{"version":2,"type":"answer","rrname":"a.example.org","rrtype":"A","rcode":"NOERROR","grouped":{"A":["198.51.100.1","198.51.100.2"],"AAAA":["2001:db8::1"],"CNAME":["b.example.org"],"TXT":["x"]}}}"#;
    let Event::Dns(d) = parse_line(line, "suricata").unwrap().unwrap() else {
        panic!()
    };
    assert_eq!(
        d.answers,
        vec![
            "198.51.100.1",
            "198.51.100.2",
            "2001:db8::1",
            "b.example.org"
        ]
    );
    let q = br#"{"timestamp":"2026-12-08T18:40:50.530992+0000","event_type":"dns","src_ip":"192.0.2.2","dest_ip":"192.0.2.1","dns":{"version":2,"type":"query","rrname":"scirius","rrtype":"AAAA"}}"#;
    let Event::Dns(d) = parse_line(q, "suricata").unwrap().unwrap() else {
        panic!()
    };
    assert!(d.answers.is_empty());
    assert_eq!(d.rrname, "scirius");
}

#[test]
fn tls_sni_extracted() {
    let Event::Tls(e) = parse("tls") else {
        panic!()
    };
    assert_eq!(e.sni.as_deref(), Some("www.example.org"));
    assert_eq!(e.version.as_deref(), Some("TLS 1.2"));
    assert_eq!(e.ja3.as_deref(), Some("9d42e90b0225e779f03141ddcd699df2"));
    assert_eq!(e.ja3s.as_deref(), Some("d154fcfa5bb4f0748e1dd1992c681104"));
    assert_eq!(
        e.ja4.as_deref(),
        Some("t13d1517h2_8daaf6152771_3cbfd9057e0d")
    );
    assert_eq!(
        e.subject.as_deref(),
        Some("C=FR, ST=IDF, L=Paris, O=Example, CN=example.org")
    );
    assert_eq!(e.dst_port, Some(443));
    assert_eq!(e.flow_id, Some(339749668511882));
}

#[test]
fn http_hostname_extracted() {
    let Event::Http(e) = parse("http") else {
        panic!()
    };
    assert_eq!(e.hostname.as_deref(), Some("www.example.org"));
    assert_eq!(e.url.as_deref(), Some("/"));
    assert_eq!(e.method.as_deref(), Some("GET"));
    assert_eq!(e.status, Some(301));
    assert_eq!(e.content_type.as_deref(), Some("text/html"));
    assert_eq!(
        e.user_agent.as_deref(),
        Some("Mozilla/5.0 (X11; Linux x86_64) Example/1.0")
    );
}

#[test]
fn fileinfo_filename_size() {
    let Event::File(e) = parse("fileinfo") else {
        panic!()
    };
    assert_eq!(e.filename.as_deref(), Some("/"));
    assert_eq!(e.size, Some(169));
    assert_eq!(
        e.sha256.as_deref(),
        Some("75c25382f7097b7ee9a01ad07b217c6e3584211cfb5003ea3e16f4cd69f50dde")
    );
    assert_eq!(e.md5.as_deref(), Some("4cf534d30b5a0841e75baf7aad4d34d1"));
    assert_eq!(e.src_ip, ip("192.0.2.2"));
    assert_eq!(e.dst_ip, ip("192.0.2.14"));
}

#[test]
fn arp_ip_mac() {
    let Event::Arp(e) = parse("arp") else {
        panic!()
    };
    assert_eq!(e.ip, ip("192.0.2.1"));
    assert_eq!(e.mac, "02:00:5e:00:53:14");
    assert_eq!(e.dataset, "live");
    assert_eq!(e.ts, t("2026-12-08T18:40:55.758773Z"));
}

#[test]
fn alert_signature_fields() {
    let Event::Alert(e) = parse("alert") else {
        panic!()
    };
    assert_eq!(e.dataset, "eternalblue.pcap");
    assert_eq!(
        e.signature,
        "ET EXPLOIT Possible ETERNALBLUE MS17-010 Heap Spray"
    );
    assert_eq!(e.signature_id, 2024217);
    assert_eq!(e.gid, 1);
    assert_eq!(e.rev, 5);
    assert_eq!(e.severity, 1);
    assert_eq!(e.category.as_deref(), Some("A Network Trojan was detected"));
    assert_eq!(e.action.as_deref(), Some("allowed"));
    assert_eq!(e.src_ip, ip("198.51.100.204"));
    assert_eq!(e.dst_ip, ip("198.51.100.203"));
    assert_eq!(e.dst_port, Some(445));
    assert_eq!(e.app_proto.as_deref(), Some("smb"));
    assert_eq!(e.flow_id, Some(506159129669167));
}

#[test]
fn stats_ignored() {
    assert!(parse_line(&fx("stats"), "suricata").unwrap().is_none());
    let anomaly = br#"{"timestamp":"2026-12-08T18:40:55.084592+0000","event_type":"anomaly"}"#;
    assert!(parse_line(anomaly, "suricata").unwrap().is_none());
}

#[test]
fn garbage_is_error() {
    assert!(parse_line(b"{not json", "suricata").is_err());
    assert!(parse_line(b"", "suricata").is_err());
}

#[test]
fn partial_line_is_error() {
    let l = fx("flow");
    assert!(parse_line(&l[..40], "suricata").is_err());
}

#[test]
fn missing_required_fields_are_errors() {
    let no_ip = br#"{"timestamp":"2026-12-08T18:40:50.530992+0000","event_type":"flow","dest_ip":"192.0.2.1","flow":{}}"#;
    assert!(parse_line(no_ip, "suricata").is_err());
    let bad_ip = br#"{"timestamp":"2026-12-08T18:40:50.530992+0000","event_type":"tls","src_ip":"nope","dest_ip":"192.0.2.1","tls":{}}"#;
    assert!(parse_line(bad_ip, "suricata").is_err());
    let no_ts = br#"{"event_type":"tls","src_ip":"192.0.2.2","dest_ip":"192.0.2.1","tls":{}}"#;
    assert!(parse_line(no_ts, "suricata").is_err());
}

#[test]
fn escaped_strings_parse() {
    let line = br#"{"timestamp":"2026-12-08T18:40:50.530992+0000","event_type":"http","src_ip":"192.0.2.2","dest_ip":"192.0.2.1","http":{"hostname":"a.example.org","url":"/\"x\""}}"#;
    let Event::Http(e) = parse_line(line, "suricata").unwrap().unwrap() else {
        panic!()
    };
    assert_eq!(e.url.as_deref(), Some("/\"x\""));
}

/// Suricata 7 (DNS v2 default) writes both `answers` and `grouped` for one
/// response: each rdata must be kept once, from `answers`.
#[test]
fn dns_answers_and_grouped_not_doubled() {
    let line = br#"{"timestamp":"2026-12-09T09:12:01.402116+0000","flow_id":1754389215718283,"in_iface":"eth0","event_type":"dns","src_ip":"10.0.1.53","src_port":53,"dest_ip":"10.0.2.14","dest_port":58233,"proto":"UDP","pkt_src":"wire/pcap","dns":{"version":2,"type":"answer","id":40211,"flags":"8180","qr":true,"rd":true,"ra":true,"opcode":0,"rrname":"www.example.com","rrtype":"A","rcode":"NOERROR","answers":[{"rrname":"www.example.com","rrtype":"CNAME","ttl":300,"rdata":"edge.example.net"},{"rrname":"edge.example.net","rrtype":"A","ttl":60,"rdata":"198.51.100.7"},{"rrname":"edge.example.net","rrtype":"A","ttl":60,"rdata":"198.51.100.8"}],"grouped":{"CNAME":["edge.example.net"],"A":["198.51.100.7","198.51.100.8"]}},"host":"suricata"}"#;
    let Some(Event::Dns(d)) = parse_line(line, "suricata").unwrap() else {
        panic!("not a dns event")
    };
    assert_eq!(
        d.answers,
        vec!["edge.example.net", "198.51.100.7", "198.51.100.8"]
    );
}

/// A malformed embedded object of another type drops only that object, not
/// the line (review M8d); the event's own object must still be valid.
#[test]
fn a_bad_embedded_object_drops_only_that_object() {
    let flow = br#"{"timestamp":"2026-12-08T18:40:50.530992+0000","event_type":"flow","src_ip":"192.0.2.2","src_port":5000,"dest_ip":"192.0.2.1","dest_port":80,"proto":"TCP","ether":{"src_macs":"not-a-list"},"alert":{"signature_id":"2024217"},"flow":{"pkts_toserver":3,"pkts_toclient":2,"bytes_toserver":300,"bytes_toclient":200,"start":"2026-12-08T18:40:40.000000+0000","end":"2026-12-08T18:40:50.000000+0000"}}"#;
    let Some(Event::Flow(f)) = parse_line(flow, "suricata").unwrap() else {
        panic!("not a flow")
    };
    assert_eq!(f.bytes_ts, 300);
    assert_eq!(f.src_mac, None, "the bad ether object is dropped");

    let alert = br#"{"timestamp":"2026-12-08T18:40:50.530992+0000","event_type":"alert","src_ip":"192.0.2.2","dest_ip":"192.0.2.1","http":{"status":"OK"},"flow":{"pkts_toserver":"x"},"alert":{"signature":"Test","signature_id":1}}"#;
    let Some(Event::Alert(a)) = parse_line(alert, "suricata").unwrap() else {
        panic!("not an alert")
    };
    assert_eq!(a.signature_id, 1);

    // The event's own object malformed: the line is rejected.
    let bad_own = br#"{"timestamp":"2026-12-08T18:40:50.530992+0000","event_type":"flow","src_ip":"192.0.2.2","dest_ip":"192.0.2.1","proto":"TCP","flow":{"pkts_toserver":"x","start":"2026-12-08T18:40:40.000000+0000","end":"2026-12-08T18:40:50.000000+0000"}}"#;
    assert!(parse_line(bad_own, "suricata").is_err());
    let null_own = br#"{"timestamp":"2026-12-08T18:40:50.530992+0000","event_type":"tls","src_ip":"192.0.2.2","dest_ip":"192.0.2.1","tls":null}"#;
    assert!(parse_line(null_own, "suricata").is_err());
}
