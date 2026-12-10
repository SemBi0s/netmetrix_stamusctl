//! "Tous les flux de ou vers cet hôte": filters kept in the URL (`fd fp fo fr`),
//! keyset pagination ("Charger plus"), CSV export of the same filters.

use super::{More, Res, host_click, link_state, loaded, raw_line};
use crate::api;
use crate::i18n::fmt_count;
use crate::pages::host_vm::{self as vm, FlowsList, Load};
use crate::shell::{health, use_app};
use crate::state::FlowDir;
use gloo_timers::callback::Timeout;
use leptos::prelude::*;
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
    let parsed = Memo::new(move |_| {
        (
            vm::parse_peer_draft(&peer.get()),
            vm::parse_port_draft(&port.get()),
            vm::parse_proto_draft(&proto.get()),
        )
    });
    let peer_err = Signal::derive(move || {
        parsed
            .with(|p| p.0.is_err())
            .then(|| "Adresse IP invalide.".to_string())
    });
    let port_err = Signal::derive(move || {
        parsed
            .with(|p| p.1.is_err())
            .then(|| "Port invalide (0 à 65535).".to_string())
    });
    // The valid drafts as a filter triple; `None` while one of them is invalid.
    type Drafts = (
        Result<Option<String>, ()>,
        Result<Option<u16>, ()>,
        Option<String>,
    );
    let valid = move |p: &Drafts| Some((p.0.clone().ok()?, p.1.ok()?, p.2.clone()));
    let pending: Rc<RefCell<Option<Timeout>>> = Rc::new(RefCell::new(None));
    Effect::new(move |_| {
        let Some((np, nport, nproto)) = parsed.with(valid) else {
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
        if parsed
            .with_untracked(valid)
            .is_some_and(|d| d != (f.peer.clone(), f.port, f.proto.clone()))
        {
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

    let has_rows = move || {
        flows.with(|l| matches!(l, Load::Ready(l) if l.raw.is_none() && !l.rows.is_empty()))
    };
    const FLOW_COLS: &[(&str, bool)] = &[
        ("Début", false),
        ("Durée", false),
        ("Source", false),
        ("Destination", false),
        ("Proto", false),
        ("App", false),
        ("Paquets →/←", true),
        ("Octets →/←", true),
        ("État", false),
    ];
    // The export is a plain link (the browser streams the file); a lost
    // session would save the login page as the CSV. Check the session
    // first, then click the link again, this time letting it through.
    let csv_link = NodeRef::<leptos::html::A>::new();
    let csv_checked = StoredValue::new(false);
    let csv_click = move |ev: leptos::ev::MouseEvent| {
        if csv_checked.get_value() {
            csv_checked.set_value(false);
            return;
        }
        ev.prevent_default();
        health::fetch_health(Box::new(move |r| {
            if health::session_alive(&r)
                && let Some(a) = csv_link.get_untracked()
            {
                csv_checked.set_value(true);
                a.click();
            }
        }));
    };
    let fs = link_state();
    let html = Signal::derive(move || {
        let st = fs.get();
        flows.with(|l| match l {
            Load::Ready(l) => {
                let rows: Vec<_> = l.rows.iter().map(|r| vm::flow_cells(r, &ip)).collect();
                vm::html_table("tbl tbl--flows", FLOW_COLS, &rows, &st)
            }
            _ => String::new(),
        })
    });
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
            <a class="nmx-btn nmx-btn--outline nmx-btn--sm flows-tools__csv" href=csv download="flux.csv"
                node_ref=csv_link on:click=csv_click>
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
            <div class="tbl-wrap tbl-wrap--flows" inner_html=move || html.get() on:click=host_click()></div>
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
