//! "Tous les flux de ou vers cet hôte": filters kept in the URL (`fd fp fo fr`),
//! keyset pagination ("Charger plus"), CSV export of the same filters.

use super::{HostLink, More, Res, loaded, raw_line};
use crate::api;
use crate::i18n::{fmt_bytes, fmt_count, fmt_time_local_secs};
use crate::pages::host_vm::{self as vm, FlowsList, Load};
use crate::shell::use_app;
use crate::state::FlowDir;
use gloo_timers::callback::Timeout;
use leptos::prelude::*;
use netmap_types::FlowRow;
use nmx_ds::{Button, ButtonVariant, Input, Size};
use std::cell::RefCell;
use std::rc::Rc;

const DEBOUNCE_MS: u32 = 350;

#[component]
pub fn FlowsCard(
    ip: String,
    #[prop(into)] flows: Signal<Load<FlowsList>>,
    #[prop(into)] more: Signal<More>,
    retry: Callback<Res>,
    load_more: Callback<()>,
) -> impl IntoView {
    let app = use_app();

    // Text inputs keep local drafts, committed to the URL after a pause and only
    // when valid, so typing does not refetch on every key. The URL stays the
    // truth: a filter reset from outside (another host) rewrites the drafts.
    let f0 = app.state.with_untracked(|s| s.flows.clone());
    let peer = RwSignal::new(f0.peer.unwrap_or_default());
    let port = RwSignal::new(f0.port.map(|p| p.to_string()).unwrap_or_default());
    let proto = RwSignal::new(f0.proto.unwrap_or_default());
    let peer_err = Signal::derive(move || {
        vm::parse_peer_draft(&peer.get())
            .is_err()
            .then(|| "Adresse IP invalide.".to_string())
    });
    let port_err = Signal::derive(move || {
        vm::parse_port_draft(&port.get())
            .is_err()
            .then(|| "Port invalide (0 à 65535).".to_string())
    });
    let drafts = move |untracked: bool| {
        let (a, b, c) = if untracked {
            (
                peer.get_untracked(),
                port.get_untracked(),
                proto.get_untracked(),
            )
        } else {
            (peer.get(), port.get(), proto.get())
        };
        Some((
            vm::parse_peer_draft(&a).ok()?,
            vm::parse_port_draft(&b).ok()?,
            vm::parse_proto_draft(&c),
        ))
    };
    let pending: Rc<RefCell<Option<Timeout>>> = Rc::new(RefCell::new(None));
    Effect::new(move |_| {
        let Some((np, nport, nproto)) = drafts(false) else {
            return;
        };
        let commit = move || {
            let same = app.state.with_untracked(|s| {
                (&s.flows.peer, s.flows.port, &s.flows.proto) == (&np, nport, &nproto)
            });
            if !same {
                app.state.update(|s| {
                    s.flows.peer = np;
                    s.flows.port = nport;
                    s.flows.proto = nproto;
                });
            }
        };
        *pending.borrow_mut() = Some(Timeout::new(DEBOUNCE_MS, commit));
    });
    Effect::new(move |_| {
        let f = app.state.with(|s| s.flows.clone());
        if drafts(true).is_some_and(|d| d != (f.peer.clone(), f.port, f.proto.clone())) {
            peer.set(f.peer.unwrap_or_default());
            port.set(f.port.map(|p| p.to_string()).unwrap_or_default());
            proto.set(f.proto.unwrap_or_default());
        }
    });

    let dir_chip = move |d: FlowDir, label: &'static str| {
        let on = move || app.state.with(|s| s.flows.dir == d);
        view! {
            <button
                type="button"
                class="chip"
                class:chip--on=on
                aria-pressed=move || on().to_string()
                on:click=move |_| {
                    if app.state.with_untracked(|s| s.flows.dir != d) {
                        app.state.update(|s| s.flows.dir = d);
                    }
                }
            >
                {label}
            </button>
        }
    };

    // The export covers the window the table shows (its own first-page query).
    let csv = {
        let ip = ip.clone();
        move || {
            app.tick.track();
            let base = flows.with(|l| match l {
                Load::Ready(l) if !l.base.is_empty() => Some(l.base.clone()),
                _ => None,
            });
            match base {
                Some(b) => vm::flows_csv_for(&ip, &b),
                None => vm::flows_csv_url(&ip, &app.state.get(), api::now()),
            }
        }
    };

    let rows = move || {
        flows.with(|l| match l {
            Load::Ready(l) => l.rows.clone(),
            _ => Vec::new(),
        })
    };
    let has_rows = move || {
        flows.with(|l| matches!(l, Load::Ready(l) if l.raw.is_none() && !l.rows.is_empty()))
    };
    let ip_row = StoredValue::new(ip);
    let total = move || {
        flows.with(|l| match l {
            Load::Ready(l) if l.raw.is_none() => Some((l.rows.len() as u64, l.total)),
            _ => None,
        })
    };
    let has_more = move || flows.with(|l| matches!(l, Load::Ready(l) if l.next_cursor.is_some()));
    let is_raw = move || flows.with(|l| matches!(l, Load::Ready(l) if l.raw.is_some()));

    view! {
        <div class="flows-tools">
            <div class="chips" role="group" aria-label="Sens des flux">
                {dir_chip(FlowDir::All, "Tous")}
                {dir_chip(FlowDir::Out, "Sortants")}
                {dir_chip(FlowDir::In, "Entrants")}
            </div>
            <Input label="Pair" placeholder="Adresse IP" value=peer error=peer_err />
            <Input label="Port" placeholder="443" value=port error=port_err />
            <Input label="Protocole" placeholder="TCP" value=proto />
            <a class="nmx-btn nmx-btn--outline nmx-btn--sm flows-tools__csv" href=csv download="flux.csv">
                "Exporter CSV"
            </a>
        </div>
        <p class="flows-note">
            "Flux terminés uniquement."
            {move || total().map(|(n, t)| format!(" {} affichés sur {}.", fmt_count(n), fmt_count(t)))}
        </p>
        {move || {
            if is_raw() {
                return match flows.get() {
                    Load::Ready(l) => raw_line(l.raw.unwrap_or_default()),
                    _ => ().into_any(),
                };
            }
            loaded(flows.get(), Res::Flows, retry, |l| {
                if l.rows.is_empty() {
                    return super::none_line("Aucun flux pour ces filtres.");
                }
                ().into_any()
            })
        }}
        <Show when=has_rows>
            <div class="tbl-wrap tbl-wrap--flows">
                <table class="tbl tbl--flows">
                    <thead>
                        <tr>
                            <th scope="col">"Début"</th>
                            <th scope="col">"Durée"</th>
                            <th scope="col">"Source"</th>
                            <th scope="col">"Destination"</th>
                            <th scope="col">"Proto"</th>
                            <th scope="col">"App"</th>
                            <th scope="col" class="r">"Paquets →/←"</th>
                            <th scope="col" class="r">"Octets →/←"</th>
                            <th scope="col">"État"</th>
                        </tr>
                    </thead>
                    <tbody>
                        <For each=rows key=vm::flow_key let:r>
                            {flow_row(r, ip_row.get_value())}
                        </For>
                    </tbody>
                </table>
            </div>
        </Show>
        <div class="flows-more">
            <Show when=has_more>
                <Button
                    variant=ButtonVariant::Outline
                    size=Size::Sm
                    disabled=Signal::derive(move || more.get() == More::Busy)
                    on_click=Callback::new(move |_| load_more.run(()))
                >
                    {move || if more.get() == More::Busy { "Chargement…" } else { "Charger plus" }}
                </Button>
            </Show>
            {move || match more.get() {
                More::Error(m) => view! { <p class="host-none" role="alert">{format!("Erreur : {m}")}</p> }.into_any(),
                _ => ().into_any(),
            }}
        </div>
    }
}

/// The host's own side is plain text, the other one links to its page.
fn endpoint(host: &str, ip: String, port: Option<u16>) -> AnyView {
    let text = vm::fmt_endpoint(&ip, port);
    if ip == host {
        view! { <span class="mono flow-self">{text}</span> }.into_any()
    } else {
        view! { <HostLink ip=ip text=text /> }.into_any()
    }
}

fn flow_row(r: FlowRow, host: String) -> impl IntoView {
    let dur = vm::fmt_duration(r.ts_start, r.ts_end);
    view! {
        <tr>
            <td class="mono">{fmt_time_local_secs(r.ts_start)}</td>
            <td class="mono">{dur}</td>
            <td>{endpoint(&host, r.src_ip.clone(), r.src_port)}</td>
            <td>{endpoint(&host, r.dst_ip.clone(), r.dst_port)}</td>
            <td>{r.proto}</td>
            <td>{r.app_proto.unwrap_or_default()}</td>
            <td class="r mono">{format!("{} / {}", fmt_count(r.pkts_ts), fmt_count(r.pkts_tc))}</td>
            <td class="r mono">{format!("{} / {}", fmt_bytes(r.bytes_ts), fmt_bytes(r.bytes_tc))}</td>
            <td>{r.state.unwrap_or_default()}</td>
        </tr>
    }
}
