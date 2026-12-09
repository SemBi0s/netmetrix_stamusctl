//! Ports and protocols dashboard (`/ports`): KPIs, protocol bars, the top-ports
//! table with a per-port detail, and a time x port heatmap drawn as SVG.

use super::graphe::{Phase, ProtoChips};
use super::graphe_vm as gvm;
use super::host::host_click;
use super::host_vm::html_table;
use super::ports_vm as vm;
use crate::api::{self, ApiError};
use crate::shell::{
    common::{EmptyState, ErrorBanner, LoadingBar},
    use_app,
};
use crate::state::{ViewState, parse_port_detail};
use leptos::prelude::*;
use netmap_types::{PortHeatmap, PortStat, PortTalker, PortsKpis, ProtoStat};
use nmx_ds::{Card, MetricStat, TabItem, Tabs};
use wasm_bindgen::JsCast;

type Key = Option<(String, u16)>;
/// A fetched value and the last error of its endpoint (the value is kept
/// when a refresh fails).
type Feed<T> = (RwSignal<Option<T>>, RwSignal<Option<String>>);

/// Every endpoint but the talkers shares one resource type (the raw body), so
/// the fetching code exists once; only the decoding is per type.
type Raw = LocalResource<Result<String, ApiError>>;

fn raw(path: impl Fn() -> String + 'static) -> Raw {
    let app = use_app();
    let fetch = Memo::new(move |_| gvm::fetch_state(&app.state.get()));
    LocalResource::new(move || {
        app.tick.track();
        let (st, path) = (fetch.get(), path());
        async move { api::get_text(&path, &st).await }
    })
}

fn feed<T: Clone + PartialEq + Send + Sync + serde::de::DeserializeOwned + 'static>(
    res: Raw,
) -> Feed<T> {
    feed_with(res, |t| api::parse::<T>(&t))
}

fn feed_with<R: Clone + Send + Sync + 'static, T: Clone + PartialEq + Send + Sync + 'static>(
    res: LocalResource<Result<R, ApiError>>,
    decode: fn(R) -> Result<T, ApiError>,
) -> Feed<T> {
    let (data, err) = (RwSignal::new(None::<T>), RwSignal::new(None::<String>));
    Effect::new(move |_| match res.get().map(|r| r.and_then(decode)) {
        None => {}
        Some(Ok(v)) => {
            err.set(None);
            if data.with_untracked(|d| d.as_ref() != Some(&v)) {
                data.set(Some(v));
            }
        }
        Some(Err(e)) => err.set(Some(e.message())),
    });
    (data, err)
}

fn tab_items() -> Vec<TabItem> {
    [("dst", "Port de destination"), ("src", "Port source")]
        .map(|(id, label)| TabItem {
            id: id.into(),
            label: label.into(),
            count: None,
        })
        .into()
}

#[component]
pub fn PortsPage() -> impl IntoView {
    let app = use_app();
    // Dataset, range and filters only: the side and the opened port have
    // their own memos, so toggling them refetches just what changed.
    let fetch = Memo::new(move |_| gvm::fetch_state(&app.state.get()));
    let side = Memo::new(move |_| app.state.with(|s| s.port_src));
    let open = Memo::new(move |_| app.state.with(|s| s.port_detail.clone()));

    let kpis = feed(raw(|| "/ports/kpis".into()));
    let protos = feed(raw(|| "/protocols".into()));
    let ports = feed(raw(move || vm::ports_path(side.get())));
    let heat = feed(raw(|| vm::HEATMAP_PATH.into()));
    // The talkers come back with the port they belong to, so a stale list is
    // never shown under another port's title.
    let talkers = feed_with(
        LocalResource::new(move || {
            app.tick.track();
            let (st, key) = (fetch.get(), open.get());
            async move {
                let text = match &key {
                    Some((p, n)) => api::get_text(&vm::talkers_path(p, *n), &st).await?,
                    None => "[]".into(),
                };
                Ok((key, text))
            }
        }),
        |(k, t): (Key, String)| Ok((k, api::parse::<Vec<PortTalker>>(&t)?)),
    );
    let errors = Signal::derive(move || {
        [kpis.1, protos.1, ports.1, heat.1, talkers.1]
            .into_iter()
            .filter_map(|e| e.get())
            .collect::<Vec<_>>()
    });

    view! {
        <PortsDashboard
            kpis=kpis.0
            protos=protos.0
            ports=ports.0
            talkers=talkers.0
            heat=heat.0
            errors=errors
        />
    }
}

/// The page body, fed by signals so the `/_ds` gallery can drive it with a
/// fixture instead of the network. `None` means "not loaded yet".
#[component]
pub fn PortsDashboard(
    #[prop(into)] kpis: Signal<Option<PortsKpis>>,
    #[prop(into)] protos: Signal<Option<Vec<ProtoStat>>>,
    #[prop(into)] ports: Signal<Option<Vec<PortStat>>>,
    #[prop(into)] talkers: Signal<Option<(Key, Vec<PortTalker>)>>,
    #[prop(into)] heat: Signal<Option<PortHeatmap>>,
    #[prop(into)] errors: Signal<Vec<String>>,
) -> impl IntoView {
    let app = use_app();
    let phase = Memo::new(move |_| match (ports.get(), protos.get()) {
        (Some(p), Some(q)) if p.is_empty() && q.is_empty() => Phase::Empty,
        (Some(_), Some(_)) => Phase::Ready,
        _ => Phase::Loading,
    });
    let loading = move || {
        (phase.get() == Phase::Loading && errors.with(|e| e.is_empty()))
            .then(|| view! { <LoadingBar /> })
    };
    let state = Memo::new(move |_| gvm::fetch_state(&app.state.get()));

    // The URL state is the only source of truth: the tab follows `ps`, and a
    // later tab click writes it back (never the initial value).
    let tab = RwSignal::new(vm::tab_id(app.state.with_untracked(|s| s.port_src)).to_string());
    Effect::new(move |_| {
        let want = vm::tab_id(app.state.with(|s| s.port_src));
        if tab.get_untracked() != want {
            tab.set(want.into());
        }
    });
    Effect::new(move |first: Option<()>| {
        let src = vm::tab_is_src(&tab.get());
        if first.is_some() && app.state.with_untracked(|s| s.port_src) != src {
            app.state.update(|s| s.port_src = src);
        }
    });
    let opened = Memo::new(move |_| app.state.with(|s| s.port_detail.clone()));
    let set_open = move |k: Key| app.state.update(|s| s.port_detail = k);
    // One click handler for the whole table: the row's button names the port.
    let pick = move |ev: leptos::ev::MouseEvent| {
        let key = ev
            .target()
            .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
            .and_then(|e| e.closest("tr").ok().flatten())
            .and_then(|tr| tr.query_selector("[data-pd]").ok().flatten())
            .and_then(|b| b.get_attribute("data-pd"))
            .and_then(|k| parse_port_detail(&k));
        if let Some(k) = key {
            let same = opened.get_untracked().as_ref() == Some(&k);
            set_open(if same { None } else { Some(k) });
        }
    };

    let kpi_tiles = move || {
        kpis.get().map(|k| {
            vm::kpi_text(&k)
                .into_iter()
                .map(|(label, value, unit)| match unit {
                    Some(u) => view! { <MetricStat label=label value=value unit=u /> }.into_any(),
                    None => view! { <MetricStat label=label value=value /> }.into_any(),
                })
                .collect_view()
        })
    };

    let bar_list = move |layer: &'static str, title: &'static str| {
        let rows = protos.with(|p| p.as_ref().map(|p| vm::bars(p, layer, vm::PROTO_ROWS)));
        let list = match rows {
            Some(r) if !r.is_empty() => view! {
                <ul class="bars">
                    {r.into_iter()
                        .map(|b| view! {
                            <li class="bar">
                                <span class="bar__name">{b.name}</span>
                                <span class="bar__track">
                                    <i class="bar__fill" style=format!("width:{}", b.width)></i>
                                </span>
                                <span class="bar__val mono">{b.value}</span>
                            </li>
                        })
                        .collect_view()}
                </ul>
            }
            .into_any(),
            _ => view! { <p class="host-none">"Aucun protocole sur cette période."</p> }.into_any(),
        };
        view! { <div><p class="eyebrow">{title}</p>{list}</div> }
    };

    // Services seen on either side, so a port opened from the other side's
    // list (deep link, tab switch) keeps its name.
    let known = RwSignal::new(Vec::<((String, u16), String)>::new());
    Effect::new(move |_| {
        let Some(p) = ports.get() else { return };
        known.update(|k| {
            for s in p.iter().filter(|s| !s.service.is_empty()) {
                if let Some(n) = s.port {
                    let key = (s.proto.to_ascii_lowercase(), n);
                    k.retain(|(x, _)| *x != key);
                    k.push((key, s.service.clone()));
                }
            }
        });
    });
    let wrap = NodeRef::<leptos::html::Div>::new();
    Effect::new(move |_| {
        let (Some(el), sel) = (wrap.get(), opened.get()) else {
            return;
        };
        ports.track();
        let want = sel.map(|(p, n)| vm::pick_key(&p, n));
        if let Ok(list) = el.query_selector_all("[data-pd]") {
            for i in 0..list.length() {
                if let Some(b) = list
                    .item(i)
                    .and_then(|n| n.dyn_into::<web_sys::Element>().ok())
                {
                    let on = b.get_attribute("data-pd") == want;
                    let _ = b.set_attribute("aria-pressed", if on { "true" } else { "false" });
                }
            }
        }
    });
    let port_table = move || {
        ports.get().map(|p| {
            // Independent of the opened port: selecting only flips aria-pressed
            // (below), so focus and scroll stay where they are.
            let rows = vm::port_rows(&p, None);
            let html = html_table("tbl", vm::PORT_COLS, &rows, &ViewState::default());
            view! { <div class="tbl-wrap tbl-wrap--ports" node_ref=wrap inner_html=html on:click=pick></div> }
        })
    };

    let detail = move || {
        let (proto, port) = opened.get()?;
        let stat = ports.with(|p| {
            p.as_ref()?
                .iter()
                .find(|s| s.port == Some(port) && s.proto.eq_ignore_ascii_case(&proto))
                .cloned()
        });
        let title = vm::port_title(
            &proto,
            port,
            &stat
                .as_ref()
                .map(|s| s.service.clone())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    known.with(|k| {
                        k.iter()
                            .find(|(x, _)| *x == (proto.to_ascii_lowercase(), port))
                            .map(|(_, v)| v.clone())
                    })
                })
                .unwrap_or_default(),
        );
        let rows = talkers.with(|t| match t {
            Some((k, rows)) if *k == Some((proto.clone(), port)) => Some(vm::talker_rows(rows)),
            _ => None,
        });
        let body = match rows {
            None => view! { <LoadingBar /> }.into_any(),
            Some(r) if r.is_empty() => {
                view! { <p class="host-none">"Aucun échange sur cette période."</p> }.into_any()
            }
            Some(r) => {
                let html = html_table("tbl", vm::TALKER_COLS, &r, &state.get());
                view! { <div class="tbl-wrap" inner_html=html on:click=host_click()></div> }
                    .into_any()
            }
        };
        let facts = stat.map(|s| {
            view! {
                <dl class="detail__list ports__facts">
                    <dt>"Flux"</dt>
                    <dd class="mono">{crate::i18n::fmt_count(s.flows)}</dd>
                    <dt>"Octets"</dt>
                    <dd class="mono">{crate::i18n::fmt_bytes(s.bytes)}</dd>
                    <dt>"Clients"</dt>
                    <dd class="mono">{crate::i18n::fmt_count(s.clients)}</dd>
                    <dt>"Serveurs"</dt>
                    <dd class="mono">{crate::i18n::fmt_count(s.servers)}</dd>
                </dl>
            }
        });
        Some(view! {
            <section class="ports__detail" aria-label=format!("Détail du port {title}")>
                <div class="ports__detail-head">
                    <h3>{format!("Détail du port {title}")}</h3>
                    <button type="button" class="chip" on:click=move |_| set_open(None)>
                        "Fermer"
                    </button>
                </div>
                {facts}
                <p class="eyebrow">"Principaux échanges client → serveur"</p>
                {body}
            </section>
        })
    };

    view! {
        <section class="page ports">
            <div class="graphe__head">
                <h1>"Ports et protocoles"</h1>
                <ProtoChips />
                <p class="graphe__legend">"Flux terminés sur la période"</p>
            </div>
            {move || {
                errors.get().into_iter().map(|m| view! { <ErrorBanner message=m /> }).collect_view()
            }}
            {loading}
            {move || (phase.get() == Phase::Empty).then(|| view! { <EmptyState /> })}
            <Show when=move || phase.get() == Phase::Ready>
                <div class="host-grid">
                    <div class="host-kpis span-12">{kpi_tiles}</div>
                    <div class="span-12">
                        <Card padding="14px">
                            <h2 class="ports__h">"Protocoles"</h2>
                            <div class="ports__protos">
                                {move || bar_list("transport", "Transport")}
                                {move || bar_list("application", "Application")}
                            </div>
                        </Card>
                    </div>
                    <div class="span-12">
                        <Card padding="14px">
                            <div class="ports__head">
                                <h2 class="ports__h">"Ports les plus utilisés"</h2>
                                <Tabs items=tab_items() value=tab />
                            </div>
                            {port_table}
                            {detail}
                        </Card>
                    </div>
                    <div class="span-12">
                        <Card padding="14px">
                            <h2 class="ports__h">"Activité par port"</h2>
                            {move || {
                                heat.get().map(|h| view! { <Heatmap data=h /> })
                            }}
                        </Card>
                    </div>
                </div>
            </Show>
        </section>
    }
}

/// Time x port grid: one SVG with a `<path>` per intensity step, the pointer
/// and the keyboard resolved on the container (no element per cell).
#[component]
fn Heatmap(data: PortHeatmap) -> impl IntoView {
    let (rows, cols) = vm::heat_dims(&data);
    let active = RwSignal::new(None::<(usize, usize)>);
    let kbd = RwSignal::new(false);
    if rows == 0 || cols == 0 {
        return view! { <p class="host-none">"Aucune activité à afficher."</p> }.into_any();
    }
    let label = vm::heat_label(&data);
    let paths = vm::heat_paths(&data);
    let tip = {
        let data = data.clone();
        move || {
            let (r, c) = active.get()?;
            Some((vm::tip_text(&data, r, c)?, r, c))
        }
    };
    let tip_style = {
        let tip = tip.clone();
        move || {
            tip().map(|(_, r, c)| {
                let x = ((c as f32 + 0.5) / cols as f32 * 100.0).clamp(14.0, 86.0);
                format!(
                    "left:{x}%;top:calc({}% + 6px)",
                    (r + 1) as f32 / rows as f32 * 100.0
                )
            })
        }
    };
    let hover = move |ev: leptos::ev::MouseEvent| {
        let Some(el) = ev.current_target() else {
            return;
        };
        let r = el
            .unchecked_into::<web_sys::Element>()
            .get_bounding_client_rect();
        let (w, h) = (r.width() as f32, r.height() as f32);
        if w > 0.0 && h > 0.0 {
            kbd.set(false);
            let (fx, fy) = (
                (ev.client_x() as f32 - r.left() as f32) / w,
                (ev.client_y() as f32 - r.top() as f32) / h,
            );
            active.set(vm::cell_at(fx, fy, rows, cols));
        }
    };
    let cur =
        move |f: fn((f32, f32, f32, f32)) -> f32| active.get().map(|(r, c)| f(vm::cell_rect(r, c)));
    let first = fmt_edge(data.buckets.first());
    let last = fmt_edge(data.buckets.last());
    let legend = vm::legend_max(&data);
    let names = data.ports.iter().take(rows).cloned().collect::<Vec<_>>();
    view! {
        <div
            class="hm"
            tabindex="0"
            role="group"
            aria-label=format!("{label} Flèches pour parcourir les cellules, Échap pour quitter.")
            on:keydown=move |ev| {
                let k = ev.key();
                if matches!(k.as_str(), "ArrowLeft" | "ArrowRight" | "ArrowUp" | "ArrowDown" | "Home" | "End") {
                    ev.prevent_default();
                }
                kbd.set(true);
                active.set(vm::step_cell(active.get_untracked(), &k, rows, cols));
            }
            on:blur=move |_| active.set(None)
        >
            <div class="hm__grid" style=format!("--rows:{rows}")>
                <ul class="hm__rows" aria-hidden="true">
                    {names.into_iter().map(|n| view! { <li>{n}</li> }).collect_view()}
                </ul>
                <div class="hm__plot">
                    <svg
                        class="hm__svg"
                        viewBox=format!("0 0 {cols} {rows}")
                        preserveAspectRatio="none"
                        aria-hidden="true"
                        on:mousemove=hover
                        on:mouseleave=move |_| active.set(None)
                    >
                        {paths
                            .into_iter()
                            .enumerate()
                            .map(|(i, d)| view! { <path class=format!("hm-c{}", i + 1) d=d /> })
                            .collect_view()}
                        <rect
                            class="hm__cur"
                            x=move || cur(|r| r.0)
                            y=move || cur(|r| r.1)
                            width=move || cur(|r| r.2)
                            height=move || cur(|r| r.3)
                        />
                    </svg>
                    <div
                        class="tl__tip"
                        style=tip_style
                        role="status"
                        aria-live=move || if kbd.get() { "polite" } else { "off" }
                    >
                        {move || tip().map(|t| t.0)}
                    </div>
                </div>
            </div>
            <div class="tl__labels">
                <span class="mono">{first}</span>
                <span class="hm__legend">
                    "Moins"
                    {(0..=vm::LEVELS)
                        .map(|i| view! { <i class=format!("hm__sw hm-c{i}")></i> })
                        .collect_view()}
                    "Plus · " {legend}
                </span>
                <span class="mono">{last}</span>
            </div>
        </div>
    }
    .into_any()
}

fn fmt_edge(t: Option<&chrono::DateTime<chrono::Utc>>) -> String {
    t.map(|t| crate::i18n::fmt_time_local(*t))
        .unwrap_or_default()
}
