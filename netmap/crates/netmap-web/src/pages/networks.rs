//! Networks dashboard (`/reseaux`): group boxes on a canvas, drill-down into
//! one group's hosts, breadcrumb, side panel with top talkers, the list of
//! groups (or hosts) as a keyboard path, and "Couples de réseaux".

use super::graphe::{Phase, detail_body};
use super::graphe_vm as gvm;
use super::networks_vm as vm;
use crate::api;
use crate::canvas::networks_geom::{hosts_text, layout_hosts};
use crate::canvas::networks_scene::{NetPick, Scene, host_layout_input};
use crate::canvas::protocol::seed_for;
use crate::canvas::{NetworksView, store};
use crate::shell::{
    BASE_PATH,
    common::{EmptyState, ErrorBanner, LoadingBar},
    side_panel::SidePanel,
    use_app,
};
use leptos::prelude::*;
use leptos_router::hooks::use_navigate;
use netmap_types::{GraphResponse, NetworksResponse, TopTalker};
use nmx_ds::{Badge, Button, ButtonVariant, Card, Size, Tone};
use std::collections::{HashMap, HashSet};

fn empty_networks() -> NetworksResponse {
    NetworksResponse {
        groups: vec![],
        edges: vec![],
        hosts: vec![],
        host_edges: vec![],
    }
}

/// Raw force positions of a group's hosts: saved ones are reused as is (a
/// reload never moves anything), missing ones are computed and saved per
/// (dataset, group).
fn host_positions(key: String, d: &NetworksResponse) -> Vec<(f32, f32)> {
    let saved = store::load(&key).unwrap_or_default();
    let pinned: HashMap<String, (f32, f32)> = saved
        .pos
        .into_iter()
        .map(|(id, [x, y])| (id, (x, y)))
        .collect();
    let (nodes, edges) = host_layout_input(&d.hosts, &d.host_edges);
    let raw = layout_hosts(&nodes, &edges, seed_for(&key), &pinned);
    let complete = d.hosts.iter().all(|h| pinned.contains_key(&h.id));
    if !complete && !d.hosts.is_empty() {
        let ids = d.hosts.iter().map(|h| h.id.as_str());
        let pos = ids
            .zip(&raw)
            .map(|(id, p)| (id, p.0, p.1))
            .collect::<Vec<_>>();
        store::save(&key, &store::encode(pos.into_iter(), std::iter::empty()));
    }
    raw
}

#[component]
pub fn NetworksPage() -> impl IntoView {
    let app = use_app();
    // The selection and the group are not part of the overview fetch.
    let fetch = Memo::new(move |_| vm::fetch_state(&app.state.get()));
    let group = Memo::new(move |_| app.state.with(|s| vm::drilled(s).map(str::to_string)));

    let overview = LocalResource::new(move || {
        app.tick.track();
        let st = fetch.get();
        async move { api::get::<NetworksResponse>(&vm::networks_path(None), &st).await }
    });
    let top = LocalResource::new(move || {
        app.tick.track();
        let st = fetch.get();
        async move {
            api::get::<Vec<TopTalker>>(&format!("/top-talkers?limit={}", vm::TOP_LIMIT), &st).await
        }
    });
    let drill = LocalResource::new(move || {
        app.tick.track();
        let st = fetch.get();
        let g = group.get();
        async move {
            match g {
                None => Ok(None),
                Some(g) => api::get::<NetworksResponse>(&vm::networks_path(Some(&g)), &st)
                    .await
                    .map(|r| Some((g, r))),
            }
        }
    });

    // Last good data: a refresh never unmounts the canvas.
    let data = RwSignal::new(empty_networks());
    let top_rows = RwSignal::new(Vec::<TopTalker>::new());
    let drill_data = RwSignal::new(None::<(String, NetworksResponse)>);
    let phase = RwSignal::new(Phase::Loading);
    let overview_err = RwSignal::new(None::<String>);
    let top_err = RwSignal::new(None::<String>);
    let drill_err = RwSignal::new(None::<String>);
    let error = Signal::derive(move || {
        overview_err
            .get()
            .or_else(|| top_err.get())
            .or_else(|| drill_err.get())
    });

    Effect::new(move |_| {
        let Some(res) = overview.get() else { return };
        match res {
            Ok(r) => {
                overview_err.set(None);
                phase.set(if r.groups.is_empty() {
                    Phase::Empty
                } else {
                    Phase::Ready
                });
                if data.with_untracked(|c| *c != r) {
                    data.set(r);
                }
            }
            Err(e) => {
                overview_err.set(Some(e.message()));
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
    Effect::new(move |_| {
        let Some(res) = drill.get() else { return };
        match res {
            Ok(Some((g, r))) => {
                drill_err.set(None);
                let next = Some((g, r));
                if drill_data.with_untracked(|c| *c != next) {
                    drill_data.set(next);
                }
            }
            Ok(None) => {
                drill_err.set(None);
                if drill_data.with_untracked(|c| c.is_some()) {
                    drill_data.set(None);
                }
            }
            Err(e) => drill_err.set(Some(e.message())),
        }
    });
    // A group with its own answer only: never the previous group's hosts.
    let drill_for_group = Signal::derive(move || {
        drill_data.with(|d| {
            d.as_ref()
                .filter(|(g, _)| Some(g) == group.get().as_ref())
                .map(|(_, r)| r.clone())
        })
    });

    view! {
        <NetworksDashboard
            data=data
            top=top_rows
            drill=drill_for_group
            phase=phase
            error=error
        />
    }
}

/// The page body, fed by signals so the `/_ds` gallery can drive it with a
/// fixture instead of the network. `drill` is the answer for the current
/// group (`None` while loading or in the overview).
#[component]
pub fn NetworksDashboard(
    #[prop(into)] data: Signal<NetworksResponse>,
    #[prop(into)] top: Signal<Vec<TopTalker>>,
    #[prop(into)] drill: Signal<Option<NetworksResponse>>,
    #[prop(into)] phase: Signal<Phase>,
    #[prop(into)] error: Signal<Option<String>>,
) -> impl IntoView {
    let app = use_app();
    let navigate = use_navigate();
    let group = Memo::new(move |_| app.state.with(|s| vm::drilled(s).map(str::to_string)));
    // Dataset, range and filters, not the selection nor the group; host
    // links built from it follow the view.
    let view_state = Memo::new(move |_| vm::fetch_state(&app.state.get()));

    // Raw force positions, computed once per (dataset, group, hosts).
    let raw = Memo::new(move |_| {
        let g = group.get()?;
        let key = vm::state_cache_key(&view_state.get(), &g);
        drill.with(|d| d.as_ref().map(|d| host_positions(key, d)))
    });
    let scene = Memo::new(move |_| match group.get() {
        None => data.with(Scene::overview),
        Some(g) => {
            let empty = empty_networks();
            data.with(|ov| {
                drill.with(|d| {
                    let raw = raw.get().unwrap_or_default();
                    Scene::drill(&g, &ov.groups, d.as_ref().unwrap_or(&empty), &raw)
                })
            })
        }
    });
    let scene_key = Memo::new(move |_| match group.get() {
        None => "overview".to_string(),
        Some(g) => format!("g:{g}"),
    });

    // Side-panel rows: keyboard focus and pointer hover are tracked apart,
    // so a mouse leaving a row never clears a focused one.
    let hover = RwSignal::new(None::<NetPick>);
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
            .with(|h| h.as_ref().map(|h| h.id().to_string()))
            .or_else(|| selected.get())
    });

    let open_group = Callback::new(move |id: Option<String>| {
        row_focus.set(None);
        row_hover.set(None);
        app.state.update(|s| {
            s.group = id;
            s.selected = None;
        });
    });
    let open_host = {
        let navigate = navigate.clone();
        Callback::new(move |ip: String| {
            navigate(
                &gvm::host_path(&ip, &app.state.get_untracked()),
                Default::default(),
            );
        })
    };
    let on_pick = Callback::new(move |p: Option<NetPick>| match p {
        Some(NetPick::Box(id)) => open_group.run(Some(id)),
        Some(NetPick::Host(ip)) => open_host.run(ip),
        Some(NetPick::Link(id)) | Some(NetPick::HostLink(id)) => {
            app.state.update(|s| s.selected = Some(id));
        }
        None => {
            if app.state.with_untracked(|s| s.selected.is_some()) {
                app.state.update(|s| s.selected = None);
            }
        }
    });
    // Escape: clear the selection first, then go up one level.
    let on_escape = Callback::new(move |_: ()| {
        let has_sel = app.state.with_untracked(|s| s.selected.is_some());
        match vm::escape_action(has_sel, group.get_untracked().is_some()) {
            vm::EscapeAction::ClearSelection => app.state.update(|s| s.selected = None),
            vm::EscapeAction::UpLevel => open_group.run(None),
            vm::EscapeAction::Nothing => {}
        }
    });
    let on_hover = Callback::new(move |h: Option<NetPick>| hover.set(h));
    let href = Callback::new(move |ip: String| gvm::host_path(&ip, &view_state.get()));
    let eyebrow = Signal::derive(move || app.state.with(|s| gvm::eyebrow(&s.range)));
    let on_focus = Callback::new(move |id: Option<String>| row_focus.set(id));
    let on_row_hover = Callback::new(move |id: Option<String>| row_hover.set(id));
    let alerted = Signal::derive(move || {
        drill.with(|d| {
            d.as_ref()
                .map(|d| {
                    d.hosts
                        .iter()
                        .filter(|h| h.alerted)
                        .map(|h| h.id.clone())
                        .collect::<HashSet<_>>()
                })
                .unwrap_or_default()
        })
    });

    let label = Signal::derive(move || {
        let n = data.with(|d| d.groups.len());
        match group.get() {
            None => format!(
                "Carte des réseaux : {n} réseaux et leurs échanges. Cliquer sur un réseau pour l'ouvrir ; glisser pour déplacer la vue, molette ou touches plus et moins pour zoomer, touche 0 pour recentrer. La liste des réseaux du panneau latéral donne le même accès au clavier."
            ),
            Some(g) => format!(
                "Hôtes du réseau {} et leurs échanges. Cliquer sur un hôte pour ouvrir sa page ; glisser pour déplacer la vue, molette ou touches plus et moins pour zoomer, touche 0 pour recentrer. La liste des hôtes du panneau latéral donne le même accès au clavier.",
                data.with(|d| vm::breadcrumb(Some(&g), &d.groups)
                    .pop()
                    .map(|c| c.label)
                    .unwrap_or(g.clone()))
            ),
        }
    });

    let detail = ViewFn::from(move || {
        let hint = |text: &'static str| view! { <p class="detail__hint">{text}</p> }.into_any();
        let Some(id) = shown.get() else {
            return if group.get().is_some() {
                hint("Survolez un hôte ou un lien, ou choisissez un hôte de la liste.")
            } else {
                hint("Survolez un réseau ou un lien, ou choisissez un réseau de la liste.")
            };
        };
        if group.get().is_some() {
            let g = drill.get().map(|d| GraphResponse {
                nodes: d.hosts,
                edges: d.host_edges,
                ..Default::default()
            });
            let d = g.and_then(|g| gvm::detail_for(&id, &g));
            return match d {
                None => view! { <p class="detail__hint mono">{id}</p> }.into_any(),
                Some(d) => {
                    let link = format!("{BASE_PATH}{}", gvm::host_path(&id, &view_state.get()));
                    detail_body(d, link, open_host)
                }
            };
        }
        if vm::is_link_id(&id) {
            return match data.with(|d| vm::link_detail(&id, &d.groups, &d.edges)) {
                None => view! { <p class="detail__hint mono">{id}</p> }.into_any(),
                Some(l) => view! {
                    <div class="detail__body">
                        <p class="detail__title">{l.title}</p>
                        <dl class="detail__list">
                            <dt>"Volume"</dt>
                            <dd class="mono">{l.bytes}</dd>
                            <dt>"Flux"</dt>
                            <dd class="mono">{l.flows}</dd>
                        </dl>
                    </div>
                }
                .into_any(),
            };
        }
        match data.with(|d| vm::group_detail(&id, &d.groups)) {
            None => view! { <p class="detail__hint mono">{id}</p> }.into_any(),
            Some(g) => {
                let open_id = id.clone();
                view! {
                    <div class="detail__body">
                        <p class="detail__title">{g.title}</p>
                        <p class="detail__badges">
                            <Badge>{if g.internal { "Interne" } else { "Externe" }}</Badge>
                        </p>
                        <dl class="detail__list">
                            {g.cidr.map(|c| view! { <dt>"Réseau"</dt><dd class="mono">{c}</dd> })}
                            <dt>"Hôtes"</dt>
                            <dd class="mono">{g.hosts}</dd>
                            <dt>"Volume"</dt>
                            <dd class="mono">{g.bytes}</dd>
                        </dl>
                        <Button
                            variant=ButtonVariant::Outline
                            size=Size::Sm
                            on_click=Callback::new(move |_| open_group.run(Some(open_id.clone())))
                        >
                            "Ouvrir ce réseau"
                        </Button>
                    </div>
                }
                .into_any()
            }
        }
    });

    let crumbs = move || {
        let g = group.get();
        let items = data.with(|d| vm::breadcrumb(g.as_deref(), &d.groups));
        let last = items.len().saturating_sub(1);
        items
            .into_iter()
            .enumerate()
            .map(|(i, c)| {
                let sep = (i > 0).then(|| view! { <li class="crumbs__sep" aria-hidden="true">"›"</li> });
                let item = match c.to {
                    Some(to) => {
                        let target = app.state.with(|s| vm::networks_href(s, to.as_deref()));
                        view! {
                            <a
                                href=format!("{BASE_PATH}{target}")
                                on:click=move |ev| {
                                    if !(ev.ctrl_key() || ev.meta_key() || ev.shift_key() || ev.button() != 0) {
                                        ev.prevent_default();
                                        open_group.run(to.clone());
                                    }
                                }
                            >
                                {c.label}
                            </a>
                        }
                        .into_any()
                    }
                    None => view! {
                        <span aria-current=(i == last).then_some("page")>{c.label}</span>
                    }
                    .into_any(),
                };
                view! { {sep}<li>{item}</li> }
            })
            .collect_view()
    };

    // Keyboard path: the groups (overview) or hosts (drill-down) as links.
    let list = move || {
        if group.get().is_none() {
            let rows = data.with(|d| vm::group_rows(&d.groups));
            let items = rows
                .into_iter()
                .map(|r| {
                    let id = r.id.clone();
                    let (i_open, i_focus, i_hover, i_sel) =
                        (id.clone(), id.clone(), id.clone(), id.clone());
                    let is_sel = move || selected.get().as_deref() == Some(i_sel.as_str());
                    view! {
                        <li>
                            <button
                                type="button"
                                class="talker talker--button"
                                class:talker--sel=is_sel
                                on:click=move |_| open_group.run(Some(i_open.clone()))
                                on:focus=move |_| on_focus.run(Some(i_focus.clone()))
                                on:blur=move |_| on_focus.run(None)
                                on:mouseenter=move |_| on_row_hover.run(Some(i_hover.clone()))
                                on:mouseleave=move |_| on_row_hover.run(None)
                            >
                                <span class="talker__label">{r.label}</span>
                                <span class="talker__bytes mono">{r.volume}</span>
                            </button>
                        </li>
                    }
                })
                .collect_view();
            let pairs = data.with(|d| vm::top_pairs(&d.groups, &d.edges, vm::PAIRS_LIMIT));
            let pair_items = pairs
                .into_iter()
                .map(|p| {
                    let focus = p.focus.clone();
                    let (f_click, f_hover) = (focus.clone(), focus.clone());
                    view! {
                        <li>
                            <button
                                type="button"
                                class="talker talker--button"
                                on:click=move |_| app.state.update(|s| s.selected = Some(f_click.clone()))
                                on:mouseenter=move |_| on_row_hover.run(Some(f_hover.clone()))
                                on:mouseleave=move |_| on_row_hover.run(None)
                            >
                                <span class="talker__label">{p.title}</span>
                                <span class="talker__bytes mono">{p.volume}</span>
                            </button>
                        </li>
                    }
                })
                .collect_view();
            view! {
                <p class="eyebrow">"Réseaux"</p>
                <ul class="talkers" aria-label="Réseaux">{items}</ul>
                <p class="eyebrow eyebrow--detail">"Couples de réseaux"</p>
                <ol class="talkers" aria-label="Couples de réseaux">{pair_items}</ol>
            }
            .into_any()
        } else {
            let hosts = drill.with(|d| d.as_ref().map(|d| d.hosts.clone()).unwrap_or_default());
            let total = hosts.len();
            let (rows, hidden) = vm::host_rows(&hosts, vm::HOST_LIST_MAX);
            let items = rows
                .into_iter()
                .map(|r| {
                    let id = r.id.clone();
                    let (i_open, i_focus, i_hover, i_sel) = (id.clone(), id.clone(), id.clone(), id.clone());
                    let is_sel = move || selected.get().as_deref() == Some(i_sel.as_str());
                    let link = format!("{BASE_PATH}{}", gvm::host_path(&id, &view_state.get()));
                    view! {
                        <li>
                            <a
                                class="talker"
                                class:talker--sel=is_sel
                                href=link
                                on:click=move |ev| {
                                    if !(ev.ctrl_key() || ev.meta_key() || ev.shift_key() || ev.button() != 0) {
                                        ev.prevent_default();
                                        open_host.run(i_open.clone());
                                    }
                                }
                                on:focus=move |_| on_focus.run(Some(i_focus.clone()))
                                on:blur=move |_| on_focus.run(None)
                                on:mouseenter=move |_| on_row_hover.run(Some(i_hover.clone()))
                                on:mouseleave=move |_| on_row_hover.run(None)
                            >
                                <span class="talker__label">{r.label}</span>
                                {r.alerted.then(|| view! {
                                    <span class="talker__alert">
                                        <Badge tone=Tone::Crit dot=true>"Alerte"</Badge>
                                    </span>
                                })}
                                <span class="talker__bytes mono">{r.volume}</span>
                            </a>
                        </li>
                    }
                })
                .collect_view();
            view! {
                <p class="eyebrow">{format!("Hôtes · {}", hosts_text(total as u64))}</p>
                <ul class="talkers" aria-label="Hôtes du réseau">{items}</ul>
                {(hidden > 0).then(|| view! {
                    <p class="detail__hint">{format!("… et {hidden} autres hôtes")}</p>
                })}
            }
            .into_any()
        }
    };

    let drill_empty = move || {
        group.get().is_some() && drill.with(|d| d.as_ref().is_some_and(|d| d.hosts.is_empty()))
    };
    let drill_loading =
        move || group.get().is_some() && drill.with(|d| d.is_none()) && error.with(Option::is_none);

    view! {
        <section class="page networks">
            <div class="graphe__head">
                <h1>"Réseaux"</h1>
                <nav class="crumbs" aria-label="Fil d'Ariane">
                    <ol>{crumbs}</ol>
                </nav>
                <span class="networks__groupby">{vm::GROUP_BY_LABEL}</span>
                <p class="graphe__legend">
                    "Cadre = réseau · Courbe = volume entre réseaux · Vert = top 10 · Cercle rouge = alerte"
                </p>
            </div>
            {move || error.get().map(|m| view! { <ErrorBanner message=m /> })}
            {move || match phase.get() {
                Phase::Loading => view! { <LoadingBar /> }.into_any(),
                Phase::Error => ().into_any(),
                Phase::Empty => view! { <EmptyState /> }.into_any(),
                Phase::Ready => {
                    view! {
                        {move || drill_loading().then(|| view! { <LoadingBar /> })}
                        <div class="graphe__layout networks__layout">
                            <NetworksView
                                scene=scene
                                scene_key=scene_key
                                label=label
                                on_pick=on_pick
                                on_escape=on_escape
                                on_hover=on_hover
                                selected=selected
                            />
                            <div class="networks__side">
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
                                <aside class="side-panel" aria-label="Navigation au clavier">
                                    <Card padding="16px">{list}</Card>
                                </aside>
                            </div>
                        </div>
                        {move || drill_empty().then(|| view! {
                            <EmptyState
                                title="Aucun hôte dans ce réseau"
                                text="Vérifiez la période ou les filtres sélectionnés."
                            />
                        })}
                    }
                        .into_any()
                }
            }}
        </section>
    }
}
