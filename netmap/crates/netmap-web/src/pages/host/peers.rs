//! "Principaux pairs" and the two services tables.

use super::{HostLink, Res, loaded, none_line, raw_line};
use crate::i18n::{fmt_bytes, fmt_count};
use crate::pages::host_vm::{self as vm, Listing, Load};
use leptos::prelude::*;
use netmap_types::{HostServices, Peer, ServiceUse};

#[component]
pub fn PeersCard(
    #[prop(into)] peers: Signal<Load<Listing<Vec<Peer>>>>,
    retry: Callback<Res>,
) -> impl IntoView {
    view! {
        {move || loaded(peers.get(), Res::Peers, retry, |l| {
            let rows = match l {
                Listing::Raw(d) => return raw_line(d),
                Listing::Data(rows) => rows,
            };
            if rows.is_empty() {
                return none_line("Aucun pair sur cette période.");
            }
            view! {
                <div class="tbl-wrap">
                    <table class="tbl">
                        <thead>
                            <tr>
                                <th scope="col">"Pair"</th>
                                <th scope="col">"Sens"</th>
                                <th scope="col">"Services"</th>
                                <th scope="col" class="r">"Octets"</th>
                                <th scope="col" class="r">"Flux"</th>
                            </tr>
                        </thead>
                        <tbody>
                            {rows.into_iter().map(peer_row).collect_view()}
                        </tbody>
                    </table>
                </div>
            }
            .into_any()
        })}
    }
}

fn peer_row(p: Peer) -> impl IntoView {
    let (glyph, word) = vm::dir_label(&p.dir);
    let name = (p.label != p.ip).then(|| p.label.clone());
    view! {
        <tr>
            <td>
                <HostLink ip=p.ip.clone() />
                {name.map(|n| view! { <span class="tbl__sub">{n}</span> })}
            </td>
            <td>
                <span aria-hidden="true">{glyph}</span>
                <span class="sr-only">{word}</span>
            </td>
            <td>{p.services.join(", ")}</td>
            <td class="r mono">{fmt_bytes(p.bytes)}</td>
            <td class="r mono">{fmt_count(p.flows)}</td>
        </tr>
    }
}

/// `client`: services the host uses; otherwise the ones it answers.
#[component]
pub fn ServicesCard(
    #[prop(into)] services: Signal<Load<Listing<HostServices>>>,
    client: bool,
    retry: Callback<Res>,
) -> impl IntoView {
    view! {
        {move || loaded(services.get(), Res::Services, retry, |l| {
            let s = match l {
                Listing::Raw(d) => return raw_line(d),
                Listing::Data(s) => s,
            };
            let rows = if client { s.as_client } else { s.as_server };
            if rows.is_empty() {
                return none_line(if client { "Aucun service utilisé." } else { "Aucun service rendu." });
            }
            view! {
                <div class="tbl-wrap">
                    <table class="tbl">
                        <thead>
                            <tr>
                                <th scope="col">"Service"</th>
                                <th scope="col" class="r">"Octets"</th>
                                <th scope="col" class="r">"Flux"</th>
                            </tr>
                        </thead>
                        <tbody>{rows.into_iter().map(service_row).collect_view()}</tbody>
                    </table>
                </div>
            }
            .into_any()
        })}
    }
}

fn service_row(s: ServiceUse) -> impl IntoView {
    view! {
        <tr>
            <td class="mono">{s.service}</td>
            <td class="r mono">{fmt_bytes(s.bytes)}</td>
            <td class="r mono">{fmt_count(s.flows)}</td>
        </tr>
    }
}
