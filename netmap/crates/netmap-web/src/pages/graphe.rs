//! Graph dashboard (`/graphe`): canvas, protocol chips, legend and side panel.

use super::graphe_vm::{self as vm, Detail, Pick};
use crate::api;
use crate::canvas::{GraphView, HoverInfo};
use crate::shell::{
    BASE_PATH,
    common::{EmptyState, ErrorBanner, LoadingBar},
    side_panel::{SidePanel, ramp_var},
    use_app,
};
use leptos::prelude::*;
use leptos_router::hooks::use_navigate;
use netmap_types::{GraphResponse, TopTalker};
use nmx_ds::{Badge, Tone};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Loading,
    /// First load failed: only the banner is shown.
    Error,
    Empty,
    Ready,
}

#[component]
pub fn GraphPage() -> impl IntoView {
    let app = use_app();
    // The selection is not part of the fetch: only dataset, range, filters.
    let fetch = Memo::new(move |_| vm::fetch_state(&app.state.get()));
    let graph = LocalResource::new(move || {
        app.tick.track();
        let st = fetch.get();
        async move { api::get::<GraphResponse>(&format!("/graph?limit={}", vm::GRAPH_LIMIT), &st).await }
    });
    let top = LocalResource::new(move || {
        app.tick.track();
        let st = fetch.get();
        async move {
            api::get::<Vec<TopTalker>>(&format!("/top-talkers?limit={}", vm::TOP_LIMIT), &st).await
        }
    });

    // Last good data: a refresh never unmounts the canvas, so node positions
    // stay put; an error keeps the previous graph and shows a banner.
    let data = RwSignal::new(GraphResponse {
        nodes: vec![],
        edges: vec![],
        ..Default::default()
    });
    let top_rows = RwSignal::new(Vec::<TopTalker>::new());
    let phase = RwSignal::new(Phase::Loading);
    let graph_err = RwSignal::new(None::<String>);
    let top_err = RwSignal::new(None::<String>);
    let error = Signal::derive(move || graph_err.get().or_else(|| top_err.get()));

    Effect::new(move |_| {
        let Some(res) = graph.get() else { return };
        match res {
            Ok(g) => {
                graph_err.set(None);
                phase.set(if g.nodes.is_empty() {
                    Phase::Empty
                } else {
                    Phase::Ready
                });
                if data.with_untracked(|c| *c != g) {
                    data.set(g);
                }
            }
            Err(e) => {
                graph_err.set(Some(e.message()));
                if phase.get_untracked() == Phase::Loading {
                    phase.set(Phase::Error);
                }
            }
        }
    });
    Effect::new(move |_| {
        let Some(res) = top.get() else { return };
        match res {
            Ok(mut t) => {
                top_err.set(None);
                t.sort_unstable_by_key(|x| x.rank);
                if top_rows.get_untracked() != t {
                    top_rows.set(t);
                }
            }
            Err(e) => top_err.set(Some(e.message())),
        }
    });

    view! {
        <GraphDashboard data=data top=top_rows phase=phase error=error />
    }
}

/// "Détail" content of an edge or node: shared with the Networks dashboard.
/// `link` is the absolute href of the host page.
pub fn detail_body(d: Detail, link: String, open_host: Callback<String>) -> AnyView {
    match d {
        Detail::Edge(e) => view! {
            <div class="detail__body">
                <p class="detail__title mono">{e.title}</p>
                <dl class="detail__list">
                    <dt>"Services"</dt>
                    <dd>{e.services}</dd>
                    <dt>"Volume"</dt>
                    <dd class="mono">{e.bytes}</dd>
                    <dt>"Flux"</dt>
                    <dd class="mono">{e.flows}</dd>
                </dl>
            </div>
        }
        .into_any(),
        Detail::Node(n) => {
            let id = n.id.clone();
            view! {
                <div class="detail__body">
                    <p class="detail__title">{n.label}</p>
                    <p class="detail__badges">
                        {n.rank.map(|r| view! {
                            <span
                                class="talker__dot"
                                style=n.step.map(|s| format!("background:{}", ramp_var(s)))
                                aria-hidden="true"
                            ></span>
                            <Badge tone=Tone::Ok>{format!("Rang #{r}")}</Badge>
                        })}
                        {n.alerted.then(|| view! { <Badge tone=Tone::Crit dot=true>"Alerte"</Badge> })}
                        <Badge>{if n.internal { "Interne" } else { "Externe" }}</Badge>
                    </p>
                    <dl class="detail__list">
                        <dt>"Volume"</dt>
                        <dd class="mono">{n.bytes}</dd>
                    </dl>
                    {n.is_host.then(|| view! {
                        <a
                            class="detail__link"
                            href=link
                            on:click=move |ev| {
                                if !(ev.ctrl_key() || ev.meta_key() || ev.shift_key() || ev.button() != 0) {
                                    ev.prevent_default();
                                    open_host.run(id.clone());
                                }
                            }
                        >
                            "Ouvrir la page de l'hôte"
                        </a>
                    })}
                </div>
            }
            .into_any()
        }
    }
}

/// Transport-protocol filter chips (`proto`), shared by the dashboards.
#[component]
pub fn ProtoChips() -> impl IntoView {
    let app = use_app();
    let chip = move |(value, label): (&'static str, &'static str)| {
        let on = move || {
            app.state.with(|s| {
                s.proto
                    .as_deref()
                    .is_some_and(|p| p.eq_ignore_ascii_case(value))
            })
        };
        view! {
            <button
                type="button"
                class="chip"
                class:chip--on=on
                aria-pressed=move || on().to_string()
                on:click=move |_| {
                    app.state
                        .update(|s| s.proto = vm::toggle_proto(s.proto.as_deref(), value));
                }
            >
                {label}
            </button>
        }
    };
    view! {
        <div class="chips" role="group" aria-label="Protocole de transport">
            {vm::PROTOS.into_iter().map(chip).collect_view()}
        </div>
    }
}

/// The page body, fed by signals so the `/_ds` gallery can drive it with a
/// fixture instead of the network.
#[component]
pub fn GraphDashboard(
    #[prop(into)] data: Signal<GraphResponse>,
    #[prop(into)] top: Signal<Vec<TopTalker>>,
    #[prop(into)] phase: Signal<Phase>,
    #[prop(into)] error: Signal<Option<String>>,
) -> impl IntoView {
    let app = use_app();
    let navigate = use_navigate();

    // Server ranks are overridden by the top-talkers list: same ranks, same
    // greens, in the canvas and in the panel.
    let ranked = Memo::new(move |_| data.with(|g| top.with(|t| vm::apply_top_ranks(g, t))));
    let alerted = Signal::derive(move || ranked.with(vm::alerted_ids));
    let key = Memo::new(move |_| vm::cache_key(&app.state.get()));

    let hover = RwSignal::new(None::<HoverInfo>);
    // Side-panel rows: keyboard focus and pointer hover are tracked apart,
    // so a mouse leaving a row never clears a focused one.
    let row_focus = RwSignal::new(None::<String>);
    let row_hover = RwSignal::new(None::<String>);
    let selected = Signal::derive(move || {
        row_focus
            .get()
            .or_else(|| row_hover.get())
            .or_else(|| app.state.with(|s| s.selected.clone()))
    });
    let shown = Signal::derive(move || {
        hover
            .with(|h| h.as_ref().map(|h| h.id.clone()))
            .or_else(|| selected.get())
    });

    let open_host = {
        let navigate = navigate.clone();
        Callback::new(move |ip: String| {
            navigate(
                &vm::host_path(&ip, &app.state.get_untracked()),
                Default::default(),
            );
        })
    };
    let on_select =
        Callback::new(
            move |id: Option<String>| match id.as_deref().map(vm::classify_pick) {
                Some(Pick::Host(ip)) => open_host.run(ip),
                Some(Pick::Edge(id)) | Some(Pick::Other(id)) => {
                    app.state.update(|s| s.selected = Some(id));
                }
                None => {
                    if app.state.with_untracked(|s| s.selected.is_some()) {
                        app.state.update(|s| s.selected = None);
                    }
                }
            },
        );
    let on_hover = Callback::new(move |h: Option<HoverInfo>| hover.set(h));
    let href = Callback::new(move |ip: String| vm::host_path(&ip, &app.state.get_untracked()));
    let eyebrow = Signal::derive(move || app.state.with(|s| vm::eyebrow(&s.range)));
    let on_focus = Callback::new(move |ip: Option<String>| row_focus.set(ip));
    let on_row_hover = Callback::new(move |ip: Option<String>| row_hover.set(ip));

    let detail = ViewFn::from(move || {
        let Some(id) = shown.get() else {
            return view! {
                <p class="detail__hint">
                    "Survolez un hôte ou un lien, ou choisissez un hôte de la liste."
                </p>
            }
            .into_any();
        };
        match ranked.with(|g| vm::detail_for(&id, g)) {
            None => view! { <p class="detail__hint mono">{id}</p> }.into_any(),
            Some(d) => {
                let link = format!(
                    "{BASE_PATH}{}",
                    vm::host_path(&id, &app.state.get_untracked())
                );
                detail_body(d, link, open_host)
            }
        }
    });

    view! {
        <section class="page graphe">
            <div class="graphe__head">
                <h1>"Graphe"</h1>
                <ProtoChips />
                <p class="graphe__legend">
                    "Taille = volume · Vert = top 10 · Cercle rouge = alerte"
                </p>
            </div>
            {move || error.get().map(|m| view! { <ErrorBanner message=m /> })}
            {move || match phase.get() {
                Phase::Loading => view! { <LoadingBar /> }.into_any(),
                Phase::Error => ().into_any(),
                Phase::Empty => view! { <EmptyState /> }.into_any(),
                Phase::Ready => {
                    view! {
                        <div class="graphe__layout">
                            <GraphView
                                data=ranked
                                cache_key=key
                                on_select=on_select
                                on_hover=on_hover
                                selected=selected
                            />
                            <SidePanel
                                top=top
                                eyebrow=eyebrow
                                detail=detail.clone()
                                href=href
                                on_open=open_host
                                alerted=alerted
                                selected=selected
                                on_focus=on_focus
                                on_hover=on_row_hover
                            />
                        </div>
                    }
                        .into_any()
                }
            }}
        </section>
    }
}
