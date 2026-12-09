use netmap_server::net::*;

fn ip(s: &str) -> u128 {
    parse_ip(s).unwrap()
}

#[test]
fn parse_ip_forms_normalise() {
    assert_eq!(
        parse_ip("fe80:0000:0000:0000:0200:00ff:fe00:0100"),
        parse_ip("fe80::200:ff:fe00:100")
    );
    assert_eq!(parse_ip("::ffff:10.0.0.1"), parse_ip("10.0.0.1"));
    assert_eq!(ip_text(parse_ip("10.0.0.1").unwrap()), "10.0.0.1");
    assert_eq!(
        ip_text(ip("fe80:0000:0000:0000:0200:00ff:fe00:0100")),
        "fe80::200:ff:fe00:100"
    );
    assert_eq!(
        u128_to_ip(ip("1.2.3.4")),
        "1.2.3.4".parse::<std::net::IpAddr>().unwrap()
    );
    assert_eq!(parse_ip("nope"), None);
}

#[test]
fn homenet_defines_internal() {
    let n = Networks::parse("192.168.0.0/16,10.0.0.0/8,172.16.0.0/12", "").unwrap();
    assert!(n.is_internal(ip("10.1.2.3")));
    assert!(!n.is_internal(ip("8.8.8.8")));
    assert!(n.is_internal(ip("127.0.0.1")));
    assert!(n.is_internal(ip("fe80::1")));
    assert!(n.is_internal(ip("::1")));
    assert!(n.is_internal(ip("169.254.1.1")));
    let e = Networks::parse("", "").unwrap();
    assert!(!e.is_internal(ip("10.1.2.3")));
    assert!(e.is_internal(ip("127.0.0.1")));
}

#[test]
fn most_specific_name_wins() {
    let n = Networks::parse("", "10.0.0.0/8=Siège,10.0.1.0/24=Serveurs").unwrap();
    assert_eq!(n.name_for(ip("10.0.1.5")), Some("Serveurs"));
    assert_eq!(n.name_for(ip("10.2.0.1")), Some("Siège"));
    assert_eq!(n.name_for(ip("11.0.0.1")), None);
}

#[test]
fn grouping() {
    let n = Networks::parse("10.0.0.0/8,fd00::/8", "10.0.1.0/24=Serveurs").unwrap();
    let g = n.group_for(ip("10.0.1.5"));
    assert!(
        matches!(&g, GroupKey::Named { name, cidr } if name == "Serveurs" && cidr == "10.0.1.0/24")
    );
    assert_eq!(g.id(), "Serveurs");
    assert_eq!(g.label(), "Serveurs");
    assert_eq!(
        n.group_for(ip("10.9.8.7")),
        GroupKey::Subnet("10.9.8.0/24".into())
    );
    assert_eq!(
        n.group_for(ip("fd00:1:2:3::9")),
        GroupKey::Subnet("fd00:1:2:3::/64".into())
    );
    assert_eq!(n.group_for(ip("8.8.8.8")), GroupKey::Internet);
    assert_eq!(GroupKey::Internet.id(), "internet");
    assert_eq!(GroupKey::Internet.label(), "Internet");
}

#[test]
fn bad_networks_string_is_error() {
    assert!(Networks::parse("", "10.0.0.0/33=X").is_err());
    assert!(Networks::parse("10.0.0.0/40", "").is_err());
    assert!(Networks::parse("", "10.0.0.0/8").is_err());
    let n = Networks::parse(
        " 10.0.0.0/8 , 192.168.0.0/16 ",
        " 10.0.0.0/8 = A , 192.168.0.0/16 = B ",
    )
    .unwrap();
    assert_eq!(n.name_for(ip("192.168.1.1")), Some("B"));
    assert!(n.is_internal(ip("192.168.1.1")));
}

#[test]
fn cidr_basics() {
    let c = Cidr::parse("10.0.0.0/8").unwrap();
    assert_eq!(c.prefix_v6, 104);
    assert!(c.contains(ip("10.255.255.255")));
    assert!(!c.contains(ip("11.0.0.0")));
    assert!(Cidr::parse("::/0").unwrap().contains(ip("1.1.1.1")));
}

#[test]
fn internet_is_a_reserved_network_name() {
    // `internet` is the id of the Internet group: a named network must not
    // shadow it.
    for names in ["10.0.1.0/24=internet", "10.0.1.0/24= Internet "] {
        let err = Networks::parse("10.0.0.0/8", names).unwrap_err();
        assert!(format!("{err:#}").contains("reserved"), "{err:#}");
    }
    assert!(Networks::parse("10.0.0.0/8", "10.0.1.0/24=Internet-Box").is_ok());
}
