//! In-memory aggregation of one batch of events into rollup deltas and the
//! `hosts` / `host_names` / `datasets` upserts (spec §5.2).

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, DurationRound, TimeDelta, Utc};

use crate::eve::{Event, FlowEv};
use crate::net::{Networks, parse_ip};
use crate::oui::{self, OuiTable};

/// One conversation rollup delta (`conv_1m` / `conv_1h`).
#[derive(Debug, Clone, PartialEq)]
pub struct ConvRow {
    pub dataset: String,
    pub bucket: DateTime<Utc>,
    pub src_ip: u128,
    pub dst_ip: u128,
    pub proto: String,
    /// Only well-known or named source ports
    /// ([`kept_src_port`](crate::query::kept_src_port)); `None` otherwise.
    pub src_port: Option<u16>,
    pub dst_port: Option<u16>,
    pub app_proto: Option<String>,
    pub bytes_ts: u64,
    pub bytes_tc: u64,
    pub pkts: u64,
    pub flows: u64,
}

/// One per-host rollup delta (`host_1m` / `host_1h`).
#[derive(Debug, Clone, PartialEq)]
pub struct HostRow {
    pub dataset: String,
    pub bucket: DateTime<Utc>,
    pub ip: u128,
    pub bytes_out: u64,
    pub bytes_in: u64,
    pub flows_out: u64,
    pub flows_in: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HostUpsert {
    pub dataset: String,
    pub ip: u128,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    pub mac: Option<String>,
    pub mac_vendor: Option<String>,
    pub internal: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NameUpsert {
    pub dataset: String,
    pub ip: u128,
    pub name: String,
    /// `dns`, `tls` or `http`.
    pub source: String,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DatasetUpsert {
    pub id: String,
    /// `live` or `replay`. Always set by the aggregator; the column is NOT NULL.
    pub kind: Option<String>,
    pub first_event: DateTime<Utc>,
    pub last_event: DateTime<Utc>,
    pub flows: u64,
    pub events: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RollupDelta {
    pub conv_1m: Vec<ConvRow>,
    pub conv_1h: Vec<ConvRow>,
    pub host_1m: Vec<HostRow>,
    pub host_1h: Vec<HostRow>,
    pub hosts: Vec<HostUpsert>,
    pub names: Vec<NameUpsert>,
    pub datasets: Vec<DatasetUpsert>,
}

type ConvKey = (
    String,
    DateTime<Utc>,
    u128,
    u128,
    String,
    Option<u16>,
    Option<u16>,
    Option<String>,
);
type HostKey = (String, DateTime<Utc>, u128);

#[derive(Default, Clone, Copy)]
struct ConvSums {
    bytes_ts: u64,
    bytes_tc: u64,
    pkts: u64,
    flows: u64,
}

#[derive(Default, Clone, Copy)]
struct HostSums {
    bytes_out: u64,
    bytes_in: u64,
    flows_out: u64,
    flows_in: u64,
}

pub struct Aggregator {
    networks: Arc<Networks>,
    oui: Option<Arc<OuiTable>>,
    conv_1m: HashMap<ConvKey, ConvSums>,
    conv_1h: HashMap<ConvKey, ConvSums>,
    host_1m: HashMap<HostKey, HostSums>,
    host_1h: HashMap<HostKey, HostSums>,
    hosts: HashMap<(String, u128), HostUpsert>,
    names: HashMap<(String, u128, String, &'static str), NameUpsert>,
    datasets: HashMap<String, DatasetUpsert>,
}

impl Aggregator {
    /// Uses the embedded IEEE registry for MAC vendors.
    pub fn new(networks: Arc<Networks>) -> Aggregator {
        Aggregator {
            networks,
            oui: None,
            conv_1m: HashMap::new(),
            conv_1h: HashMap::new(),
            host_1m: HashMap::new(),
            host_1h: HashMap::new(),
            hosts: HashMap::new(),
            names: HashMap::new(),
            datasets: HashMap::new(),
        }
    }

    /// Uses `table` instead of the embedded registry for MAC vendors.
    pub fn with_oui(mut self, table: Arc<OuiTable>) -> Aggregator {
        self.oui = Some(table);
        self
    }

    fn vendor(&self, mac: &str) -> Option<String> {
        match &self.oui {
            Some(t) => t.lookup(mac),
            None => oui::vendor_for(mac),
        }
        .map(str::to_owned)
    }

    pub fn add(&mut self, ev: &Event) {
        let ds = ev.dataset();
        let d = self
            .datasets
            .entry(ds.to_owned())
            .or_insert_with(|| DatasetUpsert {
                id: ds.to_owned(),
                kind: Some(if ds == "live" { "live" } else { "replay" }.to_owned()),
                first_event: ev.ts(),
                last_event: ev.ts(),
                flows: 0,
                events: 0,
            });
        d.events += 1;
        d.first_event = d.first_event.min(ev.ts());
        d.last_event = d.last_event.max(ev.ts());

        match ev {
            Event::Flow(f) => {
                d.flows += 1;
                self.see(ds, f.src_ip, f.ts_start, f.ts_end, None);
                self.see(ds, f.dst_ip, f.ts_start, f.ts_end, None);
                self.add_flow(f);
            }
            Event::Dns(e) => {
                self.see(ds, e.src_ip, e.ts, e.ts, None);
                self.see(ds, e.dst_ip, e.ts, e.ts, None);
                for a in &e.answers {
                    if let Some(addr) = parse_ip(a) {
                        self.name(ds, addr, &e.rrname, "dns", e.ts);
                    }
                }
            }
            Event::Tls(e) => {
                self.see(ds, e.src_ip, e.ts, e.ts, None);
                self.see(ds, e.dst_ip, e.ts, e.ts, None);
                if let Some(sni) = &e.sni {
                    self.name(ds, e.dst_ip, sni, "tls", e.ts);
                }
            }
            Event::Http(e) => {
                self.see(ds, e.src_ip, e.ts, e.ts, None);
                self.see(ds, e.dst_ip, e.ts, e.ts, None);
                if let Some(h) = &e.hostname {
                    self.name(ds, e.dst_ip, h, "http", e.ts);
                }
            }
            Event::File(e) => {
                self.see(ds, e.src_ip, e.ts, e.ts, None);
                self.see(ds, e.dst_ip, e.ts, e.ts, None);
            }
            Event::Alert(e) => {
                self.see(ds, e.src_ip, e.ts, e.ts, None);
                self.see(ds, e.dst_ip, e.ts, e.ts, None);
            }
            Event::Arp(e) => {
                let mac = (!e.mac.is_empty() && e.mac != "00:00:00:00:00:00")
                    .then(|| e.mac.to_ascii_lowercase());
                self.see(ds, e.ip, e.ts, e.ts, mac);
            }
        }
    }

    fn see(
        &mut self,
        ds: &str,
        ip: u128,
        first: DateTime<Utc>,
        last: DateTime<Utc>,
        mac: Option<String>,
    ) {
        let vendor = mac.as_deref().and_then(|m| self.vendor(m));
        let internal = self.networks.is_internal(ip);
        let h = self
            .hosts
            .entry((ds.to_owned(), ip))
            .or_insert_with(|| HostUpsert {
                dataset: ds.to_owned(),
                ip,
                first_seen: first,
                last_seen: last,
                mac: None,
                mac_vendor: None,
                internal,
            });
        h.first_seen = h.first_seen.min(first);
        h.last_seen = h.last_seen.max(last);
        if mac.is_some() {
            h.mac = mac;
            h.mac_vendor = vendor;
        }
    }

    fn name(&mut self, ds: &str, ip: u128, raw: &str, source: &'static str, ts: DateTime<Utc>) {
        let name = raw.trim().trim_end_matches('.').to_ascii_lowercase();
        // Skip empty names and IP literals (e.g. `Host: 192.0.2.1`).
        if name.is_empty() || parse_ip(&name).is_some() {
            return;
        }
        let n = self
            .names
            .entry((ds.to_owned(), ip, name.clone(), source))
            .or_insert_with(|| NameUpsert {
                dataset: ds.to_owned(),
                ip,
                name,
                source: source.to_owned(),
                first_seen: ts,
                last_seen: ts,
                count: 0,
            });
        n.count += 1;
        n.first_seen = n.first_seen.min(ts);
        n.last_seen = n.last_seen.max(ts);
    }

    fn add_flow(&mut self, f: &FlowEv) {
        let src_port = f.src_port.filter(|p| crate::query::kept_src_port(*p));
        for (step, conv, host) in [
            (TimeDelta::minutes(1), &mut self.conv_1m, &mut self.host_1m),
            (TimeDelta::hours(1), &mut self.conv_1h, &mut self.host_1h),
        ] {
            let bucket = f.ts_end.duration_trunc(step).unwrap_or(f.ts_end);
            let c = conv
                .entry((
                    f.dataset.clone(),
                    bucket,
                    f.src_ip,
                    f.dst_ip,
                    f.proto.clone(),
                    src_port,
                    f.dst_port,
                    f.app_proto.clone(),
                ))
                .or_default();
            c.bytes_ts += f.bytes_ts;
            c.bytes_tc += f.bytes_tc;
            c.pkts += f.pkts_ts + f.pkts_tc;
            c.flows += 1;

            let s = host
                .entry((f.dataset.clone(), bucket, f.src_ip))
                .or_default();
            s.bytes_out += f.bytes_ts;
            s.bytes_in += f.bytes_tc;
            s.flows_out += 1;
            let d = host
                .entry((f.dataset.clone(), bucket, f.dst_ip))
                .or_default();
            d.bytes_out += f.bytes_tc;
            d.bytes_in += f.bytes_ts;
            d.flows_in += 1;
        }
    }

    /// Returns everything aggregated since the last drain and resets.
    pub fn drain(&mut self) -> RollupDelta {
        RollupDelta {
            conv_1m: drain_conv(&mut self.conv_1m),
            conv_1h: drain_conv(&mut self.conv_1h),
            host_1m: drain_host(&mut self.host_1m),
            host_1h: drain_host(&mut self.host_1h),
            hosts: self.hosts.drain().map(|(_, v)| v).collect(),
            names: self.names.drain().map(|(_, v)| v).collect(),
            datasets: self.datasets.drain().map(|(_, v)| v).collect(),
        }
    }
}

fn drain_conv(m: &mut HashMap<ConvKey, ConvSums>) -> Vec<ConvRow> {
    m.drain()
        .map(
            |((dataset, bucket, src_ip, dst_ip, proto, src_port, dst_port, app_proto), s)| {
                ConvRow {
                    dataset,
                    bucket,
                    src_ip,
                    dst_ip,
                    proto,
                    src_port,
                    dst_port,
                    app_proto,
                    bytes_ts: s.bytes_ts,
                    bytes_tc: s.bytes_tc,
                    pkts: s.pkts,
                    flows: s.flows,
                }
            },
        )
        .collect()
}

fn drain_host(m: &mut HashMap<HostKey, HostSums>) -> Vec<HostRow> {
    m.drain()
        .map(|((dataset, bucket, ip), s)| HostRow {
            dataset,
            bucket,
            ip,
            bytes_out: s.bytes_out,
            bytes_in: s.bytes_in,
            flows_out: s.flows_out,
            flows_in: s.flows_in,
        })
        .collect()
}
