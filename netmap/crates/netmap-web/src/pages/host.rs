//! Host page (`/hotes/:ip`). Every card fetches on its own: a slow list never
//! holds the header or the KPIs back. `HostLoader` owns the requests,
//! `HostDashboard` only draws what the signals hold (so the `/_ds` gallery can
//! feed it a fixture).

mod extras;
mod flows;
mod header;
mod neighbours;
mod peers;
mod timeline;

use super::graphe::Phase;
use super::host_vm::{self as vm, FlowsList, Listing, Load};
use crate::api;
use crate::shell::{
    AppCtx,
    common::{EmptyState, ErrorBanner, LoadingBar},
    use_app,
};
use crate::state::ViewState;
use leptos::prelude::*;
use leptos::task::spawn_local;
use leptos_router::hooks::{use_navigate, use_params_map};
use netmap_types::{FlowPage, HostSummary};
use nmx_ds::{Button, ButtonVariant, Card, Size};
use serde::de::DeserializeOwned;
use wasm_bindgen::JsCast;

/// One independently loaded resource (index into the retry counters).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Res {
    Summary,
    Timeline,
    Neighbours,
    Peers,
    Services,
    Names,
    Alerts,
    Files,
    Flows,
}

const RES_COUNT: usize = 9;

/// State of the "Charger plus" button.
#[derive(Clone, Debug, PartialEq)]
pub enum More {
    Idle,
    Busy,
    Error(String),
}

/// Everything the page draws, one signal per card.
#[derive(Clone, Copy)]
pub struct HostData {
    pub summary: Signal<Load<HostSummary>>,
    // Raw bodies: each card decodes its own type where it draws, so no
    // per-type reactive machinery is instantiated for them.
    pub timeline: Signal<Raw>,
    pub neighbours: Signal<Raw>,
    pub peers: Signal<Raw>,
    pub services: Signal<Raw>,
    pub names: Signal<Raw>,
    pub alerts: Signal<Raw>,
    pub files: Signal<Raw>,
    /// The host's open baseline alerts (`AlertPage`), live only.
    pub baseline: Signal<Raw>,
    pub flows: Signal<Load<FlowsList>>,
    pub more: Signal<More>,
    pub retry: Callback<Res>,
    pub load_more: Callback<()>,
}

#[component]
pub fn HostPage() -> impl IntoView {
    let params = use_params_map();
    // The remount on a new IP (neighbour click, search) resets every card.
    let ip = Memo::new(move |_| {
        params
            .with(|p| p.get("ip"))
            .and_then(|raw| vm::parse_host_param(&raw))
    });
    move || match ip.get() {
        Some(ip) => view! { <HostLoader ip=ip /> }.into_any(),
        None => view! {
            <section class="page host">
                <EmptyState
                    title="Adresse IP invalide"
                    text="Utilisez la recherche pour retrouver l'hôte."
                />
            </section>
        }
        .into_any(),
    }
}

/// One non-generic fetch path for every card (a single set of reactive and
/// request instances in the wasm); the typed views decode from it below.
pub type Raw = Load<serde_json::Value>;

/// A refresh that fails keeps the data on screen; only a first failure shows.
///
/// `skip` holds a card back (unknown host: nothing else is worth asking).
fn use_raw(
    app: AppCtx,
    fetch: Memo<ViewState>,
    retry: RwSignal<u32>,
    skip: Signal<bool>,
    path: String,
) -> Signal<Raw> {
    let res = LocalResource::new(move || {
        app.tick.track();
        retry.track();
        let skip = skip.get();
        let st = fetch.get();
        let path = path.clone();
        async move {
            if skip {
                return Ok(serde_json::Value::Null);
            }
            api::get::<serde_json::Value>(&path, &st).await
        }
    });
    let out = RwSignal::new(Load::Loading);
    Effect::new(move |_| {
        let Some(r) = res.get() else { return };
        let next = Load::from_result(r);
        let keep =
            matches!(next, Load::Error(_)) && out.with_untracked(|o| matches!(o, Load::Ready(_)));
        if !keep && out.with_untracked(|o| *o != next) {
            out.set(next);
        }
    });
    out.into()
}

/// Typed view of a raw card; an unreadable body is that card's error.
fn typed<T>(raw: Signal<Raw>) -> Signal<Load<T>>
where
    T: DeserializeOwned + Clone + PartialEq + Send + Sync + 'static,
{
    Memo::new(move |_| raw.get().and_then(vm::decode::<T>)).into()
}

/// Body of a card from its raw answer; an unreadable body is that card's error.
pub fn card<T: DeserializeOwned>(
    raw: Raw,
    res: Res,
    retry: Callback<Res>,
    ready: impl FnOnce(T) -> AnyView,
) -> AnyView {
    loaded(raw.and_then(vm::decode::<T>), res, retry, ready)
}

/// Same, for lists that may answer the raw-retention notice.
pub fn list_card<T: DeserializeOwned>(
    raw: Raw,
    res: Res,
    retry: Callback<Res>,
    ready: impl FnOnce(T) -> AnyView,
) -> AnyView {
    loaded(
        raw.and_then(vm::decode_list::<T>),
        res,
        retry,
        |l| match l {
            Listing::Raw(d) => raw_line(d),
            Listing::Data(v) => ready(v),
        },
    )
}

/// The host's open baseline alerts, refreshed with the page (no window: an
/// open alert counts whenever it was last seen). A failed refresh keeps
/// the last list; the card is optional, so an error shows nothing.
fn use_baseline(app: AppCtx, ip: String, skip: Signal<bool>) -> Signal<Raw> {
    let path = super::alertes_vm::host_alerts_path(&ip);
    let res = LocalResource::new(move || {
        app.tick.track();
        let skip = skip.get();
        let path = path.clone();
        async move {
            if skip {
                return Ok(serde_json::Value::Null);
            }
            api::get_plain::<serde_json::Value>(&path).await
        }
    });
    let out = RwSignal::new(Load::Loading);
    Effect::new(move |_| {
        if let Some(Ok(v)) = res.get()
            && out.with_untracked(|o| !matches!(o, Load::Ready(x) if *x == v))
        {
            out.set(Load::Ready(v));
        }
    });
    out.into()
}

#[component]
fn HostLoader(ip: String) -> impl IntoView {
    let app = use_app();
    // Dataset, range and global filters: neither the selection nor the flow filters.
    let fetch = Memo::new(move |_| vm::fetch_state(&app.state.get()));
    let retries: [RwSignal<u32>; RES_COUNT] = std::array::from_fn(|_| RwSignal::new(0));
    let r = move |res: Res| retries[res as usize];

    let sum_raw = use_raw(
        app,
        fetch,
        r(Res::Summary),
        Signal::stored(false),
        vm::host_api(&ip, ""),
    );
    let summary = typed::<HostSummary>(sum_raw);
    // 404 on the summary: the other cards are never asked.
    let unknown = Memo::new(move |_| sum_raw.with(|s| matches!(s, Load::NotFound)));
    let raw = |res: Res, suffix: &str| {
        use_raw(
            app,
            fetch,
            r(res),
            unknown.into(),
            vm::host_api(&ip, suffix),
        )
    };
    let timeline = raw(Res::Timeline, "/timeline?step=auto");
    let neighbours = raw(
        Res::Neighbours,
        &format!("/neighbours?limit={}", vm::NEIGHBOURS_LIMIT),
    );
    let peers = raw(Res::Peers, &format!("/peers?limit={}", vm::PEERS_LIMIT));
    let services = raw(Res::Services, "/services");
    let names = raw(Res::Names, "/names");
    let alerts = raw(Res::Alerts, "/alerts");
    let files = raw(Res::Files, "/files");
    let baseline = use_baseline(app, ip.clone(), unknown.into());

    // Flows: first page on a key change (window or filters), then keyset pages
    // on demand. No 30 s refresh: it would drop the pages already appended.
    // The key is the window and the flow filters only: the global proto/port
    // are not sent to this table, so changing them must not reset the pages.
    let flows_key = Memo::new(move |_| {
        let st = ViewState {
            proto: None,
            port: None,
            ..fetch.get()
        };
        (st, app.state.with(|s| s.flows.clone()))
    });
    let flows = RwSignal::new(Load::<FlowsList>::Loading);
    let more = RwSignal::new(More::Idle);
    let flows_res = LocalResource::new({
        let ip = ip.clone();
        move || {
            retries[Res::Flows as usize].track();
            let key = flows_key.get();
            let skip = unknown.get();
            let st = ViewState {
                flows: key.1.clone(),
                ..key.0.clone()
            };
            let base = vm::flows_query(&st, api::now());
            let path = vm::flows_path(&ip, &base, None);
            async move {
                if skip {
                    return (key, Ok(FlowsList::default()));
                }
                let res = api::get_plain::<serde_json::Value>(&path)
                    .await
                    .and_then(Listing::<FlowPage>::from_value)
                    .map(|l| FlowsList::first(base, l));
                (key, res)
            }
        }
    });
    Effect::new(move |_| {
        flows_key.track();
        retries[Res::Flows as usize].track();
        flows.set(Load::Loading);
        more.set(More::Idle);
    });
    Effect::new(move |_| {
        let Some((key, res)) = flows_res.get() else {
            return;
        };
        // The resource keeps its previous value while it reloads: only the
        // answer to the current filters counts.
        if key != flows_key.get_untracked() {
            return;
        }
        flows.set(Load::from_result(res));
        more.set(More::Idle);
    });

    let load_more = Callback::new({
        let ip = ip.clone();
        move |_: ()| {
            if more.get_untracked() == More::Busy {
                return;
            }
            let Some((base, cursor)) = flows.with_untracked(|l| match l {
                Load::Ready(l) => l.next_cursor.clone().map(|c| (l.base.clone(), c)),
                _ => None,
            }) else {
                return;
            };
            more.set(More::Busy);
            let path = vm::flows_path(&ip, &base, Some(&cursor));
            spawn_local(async move {
                let res = api::get_plain::<serde_json::Value>(&path)
                    .await
                    .and_then(Listing::<FlowPage>::from_value);
                let same = {
                    let base = base.clone();
                    move || flows.with_untracked(|l| matches!(l, Load::Ready(l) if l.base == base))
                };
                // The filters may have changed meanwhile: a late answer is dropped.
                if !same() {
                    return;
                }
                match res {
                    Ok(Listing::Data(page)) => {
                        flows.update(|l| {
                            if let Load::Ready(l) = l {
                                l.append(&base, page);
                            }
                        });
                        more.set(More::Idle);
                    }
                    Ok(Listing::Raw(_)) => more.set(More::Idle),
                    Err(e) => more.set(More::Error(e.message())),
                }
            });
        }
    });

    let retry = Callback::new(move |res: Res| retries[res as usize].update(|n| *n += 1));
    let data = HostData {
        summary,
        timeline,
        neighbours,
        peers,
        services,
        names,
        alerts,
        files,
        baseline,
        flows: flows.into(),
        more: more.into(),
        retry,
        load_more,
    };
    view! { <HostDashboard ip=ip data=data /> }
}

/// The page body, fed by signals so the `/_ds` gallery can drive it with a
/// fixture instead of the network.
#[component]
pub fn HostDashboard(ip: String, data: HostData) -> impl IntoView {
    // A Memo: the cards are rebuilt only when this flips, not on every load.
    let unknown = Memo::new(move |_| data.summary.with(|s| matches!(s, Load::NotFound)));
    let ip_title = ip.clone();
    view! {
        <section class="page host">
            <header::HostHeader ip=ip_title summary=data.summary />
            {move || {
                if unknown.get() {
                    view! {
                        <EmptyState
                            title="Hôte jamais vu dans ce jeu de données"
                            text="Vérifiez l'adresse, la période ou le jeu de données sélectionné."
                        />
                    }
                        .into_any()
                } else {
                    view! { <HostCards ip=ip.clone() data=data /> }.into_any()
                }
            }}
        </section>
    }
}

#[component]
fn HostCards(ip: String, data: HostData) -> impl IntoView {
    let retry = data.retry;
    let ip_n = ip.clone();
    // "Alertes de ligne de base": left out when the host has none open.
    let links = link_state();
    let ip_b = ip.clone();
    let baseline = Memo::new(move |_| {
        data.baseline.with(|b| match b {
            Load::Ready(v) => serde_json::from_value::<netmap_types::AlertPage>(v.clone())
                .ok()
                .map(|p| super::alertes_vm::host_alerts_html(&p, &ip_b, &links.get()))
                .filter(|h| !h.is_empty()),
            _ => None,
        })
    });
    let baseline_card = move || {
        baseline.get().map(|h| {
            view! {
                <Panel title="Alertes de ligne de base" class="span-12">
                    <div inner_html=h></div>
                </Panel>
            }
        })
    };
    view! {
        <header::Kpis summary=data.summary retry=retry />
        <div class="host-grid">
            {baseline_card}
            <Panel title="Trafic dans le temps" class="span-8">
                <timeline::TimelineCard timeline=data.timeline retry=retry />
            </Panel>
            <Panel title="Voisins" class="span-4">
                <neighbours::NeighboursCard ip=ip_n neighbours=data.neighbours retry=retry />
            </Panel>
            <Panel title="Principaux pairs" class="span-6">
                {peers::peers_card(data.peers, retry)}
            </Panel>
            <Panel title="Services utilisés (client)" class="span-3">
                {peers::services_card(data.services, true, retry)}
            </Panel>
            <Panel title="Services rendus (serveur)" class="span-3">
                {peers::services_card(data.services, false, retry)}
            </Panel>
            <Panel title="Noms contactés" class="span-4">
                {extras::names_card(data.names, retry)}
            </Panel>
            <Panel title="Alertes impliquant cet hôte" class="span-4">
                {extras::alerts_card(data.alerts, retry)}
            </Panel>
            <Panel title="Fichiers transférés" class="span-4">
                {extras::files_card(data.files, retry)}
            </Panel>
            <Panel title="Tous les flux de ou vers cet hôte" class="span-12">
                <flows::FlowsCard
                    ip=ip
                    flows=data.flows
                    more=data.more
                    retry=retry
                    load_more=data.load_more
                />
            </Panel>
        </div>
    }
}

/// A titled card of the grid (`span-N` picks its width).
#[component]
pub fn Panel(title: &'static str, class: &'static str, children: Children) -> impl IntoView {
    view! {
        <section class=format!("host-panel {class}") aria-label=title>
            <Card padding="14px">
                <h2 class="eyebrow">{title}</h2>
                {children()}
            </Card>
        </section>
    }
}

/// Body of a card by load state: bar, error with its own retry, or the data.
pub fn loaded<T>(
    l: Load<T>,
    res: Res,
    retry: Callback<Res>,
    ready: impl FnOnce(T) -> AnyView,
) -> AnyView {
    match l {
        Load::Loading => view! { <LoadingBar /> }.into_any(),
        Load::Error(m) => view! {
            <div class="host-err">
                <ErrorBanner message=m />
                <Button
                    variant=ButtonVariant::Outline
                    size=Size::Sm
                    on_click=Callback::new(move |_| retry.run(res))
                >
                    "Réessayer"
                </Button>
            </div>
        }
        .into_any(),
        Load::NotFound => ().into_any(),
        Load::Ready(v) => ready(v),
    }
}

/// Phase of a card whose raw body decodes to `T`; undecodable counts as an error.
pub fn phase_raw<T: DeserializeOwned>(raw: &Raw, is_empty: impl Fn(&T) -> bool) -> Phase {
    match raw {
        Load::Ready(v) => match vm::decode::<T>(v.clone()) {
            Ok(t) if is_empty(&t) => Phase::Empty,
            Ok(_) => Phase::Ready,
            Err(_) => Phase::Error,
        },
        Load::Loading => Phase::Loading,
        _ => Phase::Error,
    }
}

/// One delegated click handler for every host link of a table built by
/// [`vm::html_table`]: plain clicks navigate in the app, modified ones keep
/// the browser's behaviour (the `href` is real).
pub fn host_click() -> impl Fn(leptos::ev::MouseEvent) + 'static {
    let app = use_app();
    let navigate = use_navigate();
    move |ev| {
        if ev.ctrl_key() || ev.meta_key() || ev.shift_key() || ev.button() != 0 {
            return;
        }
        let ip = ev
            .target()
            .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
            .and_then(|e| e.closest("a[data-ip]").ok().flatten())
            .and_then(|a| a.get_attribute("data-ip"));
        // Re-checked at click time: only a real address navigates.
        if let Some(ip) = ip.and_then(|ip| vm::parse_host_param(&ip)) {
            ev.prevent_default();
            navigate(
                &vm::host_path(&ip, &app.state.get_untracked()),
                Default::default(),
            );
        }
    }
}

/// The part of the view state that host links carry.
pub fn link_state() -> Memo<ViewState> {
    let app = use_app();
    Memo::new(move |_| vm::fetch_state(&app.state.get()))
}

/// A scrolling table, or the empty line.
pub fn table(
    cols: &'static [(&'static str, bool)],
    rows: Vec<Vec<vm::Cell>>,
    empty: &'static str,
) -> AnyView {
    if rows.is_empty() {
        return none_line(empty);
    }
    // Rebuilt when the carried state (dataset, range, filters) changes, so the
    // hrefs of middle-click and new-tab never go stale.
    let fs = link_state();
    let html = move || vm::html_table("tbl", cols, &rows, &fs.get());
    view! { <div class="tbl-wrap" inner_html=html on:click=host_click()></div> }.into_any()
}

/// Empty-list line shared by the table cards.
pub fn none_line(text: &'static str) -> AnyView {
    view! { <p class="host-none">{text}</p> }.into_any()
}

/// Notice shown instead of a list beyond the raw retention.
pub fn raw_line(days: u32) -> AnyView {
    view! { <p class="host-none">{vm::raw_text(days)}</p> }.into_any()
}
