//! "Principaux pairs" and the two services tables.

use super::{Raw, Res, list_card, table};
use crate::i18n::{fmt_bytes, fmt_count};
use crate::pages::host_vm::{self as vm, Cell};
use leptos::prelude::*;
use netmap_types::{HostServices, Peer};

const PEER_COLS: &[(&str, bool)] = &[
    ("Pair", false),
    ("Sens", false),
    ("Services", false),
    ("Octets", true),
    ("Flux", true),
];
const SERVICE_COLS: &[(&str, bool)] = &[("Service", false), ("Octets", true), ("Flux", true)];

pub fn peers_card(peers: Signal<Raw>, retry: Callback<Res>) -> impl IntoView {
    move || {
        list_card::<Vec<Peer>>(peers.get(), Res::Peers, retry, |rows| {
            let rows = rows
                .into_iter()
                .map(|p| {
                    let (g, w) = vm::dir_label(&p.dir);
                    let sub = (p.label != p.ip).then(|| p.label.clone());
                    vec![
                        Cell::Host(p.ip.clone(), p.ip, sub),
                        Cell::Dir(g, w),
                        Cell::Text(p.services.join(", ")),
                        Cell::Num(fmt_bytes(p.bytes)),
                        Cell::Num(fmt_count(p.flows)),
                    ]
                })
                .collect();
            table(PEER_COLS, rows, "Aucun pair sur cette période.")
        })
    }
}

/// `client`: services the host uses; otherwise the ones it answers.
pub fn services_card(services: Signal<Raw>, client: bool, retry: Callback<Res>) -> impl IntoView {
    move || {
        list_card::<HostServices>(services.get(), Res::Services, retry, |s| {
            let rows = if client { s.as_client } else { s.as_server };
            let rows = rows
                .into_iter()
                .map(|u| {
                    vec![
                        Cell::Mono(u.service),
                        Cell::Num(fmt_bytes(u.bytes)),
                        Cell::Num(fmt_count(u.flows)),
                    ]
                })
                .collect();
            let empty = if client {
                "Aucun service utilisé."
            } else {
                "Aucun service rendu."
            };
            table(SERVICE_COLS, rows, empty)
        })
    }
}
