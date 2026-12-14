//! Flow paths dashboard (`/chemins`): a three-column Sankey (source, service,
//! destination) drawn as SVG, with the path under the pointer or keyboard
//! focus highlighted from end to end and described in the side panel.

use super::graphe::Phase;
use super::graphe_vm as gvm;
use super::paths_vm::{self as vm, Focus, LabelMode};
use crate::api;
use crate::shell::{
    BASE_PATH,
    common::{EmptyState, ErrorBanner, LoadingBar},
    side_panel::SidePanel,
    use_app,
};
use crate::state::PATHS_CHOICES;
use leptos::prelude::*;
use leptos_router::hooks::use_navigate;
use netmap_types::{FlowPath, PathsResponse, TopTalker};
use nmx_ds::{Badge, Tone};
use send_wrapper::SendWrapper;
use wasm_bindgen::{JsCast, closure::Closure};
use web_sys::ResizeObserver;

#[component]
pub fn PathsPage() -> impl IntoView {
    let app = use_app();
    // Dataset, range and filters, not the selection nor the path count.
    let fetch = Memo::new(move |_| vm::fetch_state(&app.state.get()));
    let count = Memo::new(move |_| app.state.with(|s| s.paths));

    let paths = LocalResource::new(move || {
        app.tick.track();
        let st = fetch.get();
        let n = count.get();
        async move { api::get::<PathsResponse>(&vm::paths_path(n), &st).await }
    });
    let top = LocalResource::new(move || {
        app.tick.track();
        let st = fetch.get();
        async move {
            api::get::<Vec<TopTalker>>(&format!("/top-talkers?limit={}", vm::TOP_LIMIT), &st).await
        }
    });

    // Last good data: a refresh never unmounts the diagram.
    let data = RwSignal::new(Vec::<FlowPath>::new());
    let top_rows = RwSignal::new(Vec::<TopTalker>::new());
    let phase = RwSignal::new(Phase::Loading);
    let paths_err = RwSignal::new(None::<String>);
    let top_err = RwSignal::new(None::<String>);
    let error = Signal::derive(move || paths_err.get().or_else(|| top_err.get()));

    Effect::new(move |_| {
        let Some(res) = paths.get() else { return };
        match res {
            Ok(r) => {
                paths_err.set(None);
                phase.set(if r.paths.is_empty() {
                    Phase::Empty
                } else {
                    Phase::Ready
                });
                if data.with_untracked(|c| *c != r.paths) {
                    data.set(r.paths);
                }
            }
            Err(e) => {
                paths_err.set(Some(e.message()));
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

    view! { <PathsDashboard data=data top=top_rows phase=phase error=error /> }
}

/// Keeps the box size in two signals (height drives the layout, width only
/// the x positions) while the element is mounted.
fn observe_size(el: NodeRef<leptos::html::Div>, width: RwSignal<f32>, height: RwSignal<f32>) {
    Effect::new(move |_| {
        let Some(el) = el.get() else { return };
        let target: web_sys::Element = el.unchecked_into();
        let read = {
            let target = target.clone();
            move || {
                let (w, h) = (target.client_width() as f32, target.client_height() as f32);
                if w > 0.0 && (width.get_untracked() - w).abs() >= 1.0 {
                    width.set(w);
                }
                if h > 0.0 && (height.get_untracked() - h).abs() >= 1.0 {
                    height.set(h);
                }
            }
        };
        read();
        let cb = Closure::<dyn FnMut()>::new(read);
        let Ok(ro) = ResizeObserver::new(cb.as_ref().unchecked_ref()) else {
            return;
        };
        ro.observe(&target);
        let held = SendWrapper::new((ro, cb));
        on_cleanup(move || {
            held.0.disconnect();
            drop(held);
        });
    });
}

/// The page body, fed by signals so the `/_ds` gallery can drive it with a
/// fixture instead of the network.
#[component]
pub fn PathsDashboard(
    #[prop(into)] data: Signal<Vec<FlowPath>>,
    #[prop(into)] top: Signal<Vec<TopTalker>>,
    #[prop(into)] phase: Signal<Phase>,
    #[prop(into)] error: Signal<Option<String>>,
) -> impl IntoView {
    let app = use_app();
    let navigate = use_navigate();

    let wrap = NodeRef::<leptos::html::Div>::new();
    let width = RwSignal::new(900.0f32);
    let height = RwSignal::new(520.0f32);
    observe_size(wrap, width, height);

    // The layout only follows the data and the height; the width moves x.
    let model = Memo::new(move |_| {
        let h = vm::layout_height(height.get());
        data.with(|d| vm::build_model(d, h))
    });
    let geom = Memo::new(move |_| vm::geom(width.get()));

    // Pointer and keyboard are tracked apart, so a mouse leaving a link never
    // clears a keyboard focus.
    let hover = RwSignal::new(None::<Focus>);
    let key_focus = RwSignal::new(None::<usize>);
    let selected = Memo::new(move |_| {
        app.state
            .with(|s| data.with(|d| vm::selected_path(d, s.selected.as_deref())))
    });
    let active = Memo::new(move |_| {
        hover
            .get()
            .or_else(|| key_focus.get().map(Focus::Path))
            .or_else(|| selected.get().map(Focus::Path))
    });
    let lit = Memo::new(move |_| model.with(|m| vm::highlight(m, active.get())));

    let select = Callback::new(move |i: usize| {
        let id = data.with(|d| d.get(i).map(vm::path_id));
        app.state.update(|s| s.selected = id);
    });
    let open_target = {
        let navigate = navigate.clone();
        Callback::new(move |target: String| navigate(&target, Default::default()))
    };
    let open_host = {
        let navigate = navigate.clone();
        Callback::new(move |ip: String| {
            navigate(
                &gvm::host_path(&ip, &app.state.get_untracked()),
                Default::default(),
            );
        })
    };
    let href = Callback::new(move |ip: String| gvm::host_path(&ip, &app.state.get_untracked()));
    let eyebrow = Signal::derive(move || app.state.with(|s| vm::eyebrow(&s.range)));
    let clear = move || {
        if app.state.with_untracked(|s| s.selected.is_some()) {
            app.state.update(|s| s.selected = None);
        }
    };

    let detail = ViewFn::from(move || {
        let hint = |t: &'static str| view! { <p class="detail__hint">{t}</p> }.into_any();
        match active.get() {
            None => hint("Survolez un chemin ou un nœud, ou choisissez un chemin au clavier."),
            Some(Focus::Path(i)) => match data.with(|d| d.get(i).map(vm::path_detail)) {
                None => hint("Ce chemin n'est plus affiché."),
                Some(d) => view! {
                    <div class="detail__body">
                        <p class="detail__title mono">{d.title}</p>
                        <dl class="detail__list">
                            <dt>"Volume"</dt>
                            <dd class="mono">{d.bytes}</dd>
                            <dt>"Flux"</dt>
                            <dd class="mono">{d.flows}</dd>
                            <dt>"Première vue"</dt>
                            <dd class="mono">{d.first}</dd>
                            <dt>"Dernière vue"</dt>
                            <dd class="mono">{d.last}</dd>
                        </dl>
                    </div>
                }
                .into_any(),
            },
            Some(Focus::Link(l)) => match data.with(|d| model.with(|m| vm::link_detail(m, d, l))) {
                None => hint("Ce lien n'est plus affiché."),
                Some(d) => {
                    if let Some(p) = d.single
                        && let Some(pd) = data.with(|d| d.get(p).map(vm::path_detail))
                    {
                        {
                            return view! {
                                <div class="detail__body">
                                    <p class="detail__title mono">{pd.title}</p>
                                    <dl class="detail__list">
                                        <dt>"Volume"</dt>
                                        <dd class="mono">{pd.bytes}</dd>
                                        <dt>"Flux"</dt>
                                        <dd class="mono">{pd.flows}</dd>
                                        <dt>"Première vue"</dt>
                                        <dd class="mono">{pd.first}</dd>
                                        <dt>"Dernière vue"</dt>
                                        <dd class="mono">{pd.last}</dd>
                                    </dl>
                                </div>
                            }
                            .into_any();
                        }
                    }
                    view! {
                        <div class="detail__body">
                            <p class="detail__title mono">{d.title}</p>
                            <dl class="detail__list">
                                <dt>"Chemins"</dt>
                                <dd class="mono">{d.paths}</dd>
                                <dt>"Volume"</dt>
                                <dd class="mono">{d.bytes}</dd>
                                <dt>"Flux"</dt>
                                <dd class="mono">{d.flows}</dd>
                            </dl>
                        </div>
                    }
                    .into_any()
                }
            },
            Some(Focus::Node(c, i)) => {
                let st = app.state.get_untracked();
                match model.with(|m| vm::node_detail(m, &st, c, i)) {
                    None => hint("Ce nœud n'est plus affiché."),
                    Some(d) => {
                        let host = d.host.clone();
                        let mono = if c == 1 {
                            "detail__title"
                        } else {
                            "detail__title mono"
                        };
                        view! {
                            <div class="detail__body">
                                <p class=mono>{d.id}</p>
                                <p class="detail__badges"><Badge tone=Tone::Neutral>{d.column}</Badge></p>
                                <dl class="detail__list">
                                    <dt>"Volume"</dt>
                                    <dd class="mono">{d.bytes}</dd>
                                    <dt>"Chemins"</dt>
                                    <dd class="mono">{d.paths}</dd>
                                </dl>
                                {host.map(|h| {
                                    let link = format!("{BASE_PATH}{h}");
                                    view! {
                                        <a
                                            class="detail__link"
                                            href=link
                                            on:click=move |ev| {
                                                if !(ev.ctrl_key() || ev.meta_key() || ev.shift_key() || ev.button() != 0) {
                                                    ev.prevent_default();
                                                    open_target.run(h.clone());
                                                }
                                            }
                                        >
                                            "Ouvrir la page de l'hôte"
                                        </a>
                                    }
                                })}
                            </div>
                        }
                        .into_any()
                    }
                }
            }
        }
    });

    let count_chip = move |n: u32| {
        let on = move || app.state.with(|s| s.paths == n);
        view! {
            <button
                type="button"
                class="chip"
                class:chip--on=on
                aria-pressed=move || on().to_string()
                on:click=move |_| app.state.update(|s| s.paths = n)
            >
                {format!("Top {n}")}
            </button>
        }
    };

    // The SVG: links first (under), then nodes, then column titles.
    let diagram = move || {
        let m = model.get();
        let g = geom.get();
        let chars = vm::label_chars(&g);
        let links = m
            .layout
            .links
            .iter()
            .enumerate()
            .map(|(i, l)| {
                let (x0, y0, x1, y1) = vm::link_ends(&g, l);
                let d = vm::link_d(x0, y0, x1, y1);
                let w = l.width.max(1.0);
                let on = move || lit.with(|h| h.as_ref().is_some_and(|h| h.links.contains(&i)));
                let off = move || lit.with(|h| h.as_ref().is_some_and(|h| !h.links.contains(&i)));
                view! {
                    <path
                        class="sk-link"
                        class:sk-link--on=on
                        class:sk-link--dim=off
                        d=d
                        stroke-width=w
                        on:mouseenter=move |_| hover.set(Some(Focus::Link(i)))
                        on:mouseleave=move |_| hover.set(None)
                        on:click=move |ev| {
                            ev.stop_propagation();
                            if let Some(p) = model.with(|m| vm::link_click_target(m, i)) {
                                select.run(p);
                            }
                        }
                    />
                }
            })
            .collect_view();
        let st = app.state.get_untracked();
        let nodes = m
            .layout
            .columns
            .iter()
            .enumerate()
            .flat_map(|(c, col)| {
                col.iter()
                    .enumerate()
                    .map(|(i, n)| (c as u8, i, n))
                    .collect::<Vec<_>>()
            })
            .map(|(c, i, n)| {
                let x = g.xs[c as usize];
                let y = n.y0 + vm::HEAD;
                let h = (n.y1 - n.y0).max(1.0);
                let cy = y + h / 2.0;
                let name = vm::display_label(&n.id);
                let bytes = crate::i18n::fmt_bytes(n.value as u64);
                let tip = format!("{name} · {bytes}");
                let target = vm::node_target(c, &n.id, &st);
                let linked = target.is_some();
                let on = move || lit.with(|h| h.as_ref().is_some_and(|h| h.nodes.contains(&(c, i))));
                let off = move || lit.with(|h| h.as_ref().is_some_and(|h| !h.nodes.contains(&(c, i))));
                let (lx, anchor) = if c == 2 {
                    (x - 6.0, "end")
                } else {
                    (x + vm::NODE_W + 6.0, "start")
                };
                let mode = vm::label_mode(h);
                let text_class = if c == 1 { "sk-label" } else { "sk-label mono" };
                let label = (mode != LabelMode::Hidden).then(|| vm::truncate_label(name, chars));
                let (ly, by) = if mode == LabelMode::NameAndBytes {
                    (cy - 2.0, Some(cy + 12.0))
                } else {
                    (cy + 4.0, None)
                };
                view! {
                    <g
                        class="sk-node"
                        class:sk-node--link=linked
                        class:sk-node--on=on
                        class:sk-node--dim=off
                        on:mouseenter=move |_| hover.set(Some(Focus::Node(c, i)))
                        on:mouseleave=move |_| hover.set(None)
                        on:click=move |ev| {
                            ev.stop_propagation();
                            if let Some(t) = target.clone() {
                                open_target.run(t);
                            }
                        }
                    >
                        <title>{tip}</title>
                        <rect x=x y=y width=vm::NODE_W height=h rx="2" />
                        {label.map(|l| view! {
                            <text class=text_class x=lx y=ly text-anchor=anchor>{l}</text>
                        })}
                        {by.map(|by| view! {
                            <text class="sk-label sk-label--bytes mono" x=lx y=by text-anchor=anchor>
                                {bytes}
                            </text>
                        })}
                    </g>
                }
            })
            .collect_view();
        let titles = vm::COLUMN_TITLES
            .iter()
            .enumerate()
            .map(|(c, t)| {
                let (x, anchor) = if c == 2 {
                    (g.xs[2] + vm::NODE_W, "end")
                } else {
                    (g.xs[c], "start")
                };
                view! { <text class="sk-title" x=x y="18" text-anchor=anchor>{*t}</text> }
            })
            .collect_view();
        view! {
            {links}
            {nodes}
            {titles}
        }
    };

    let diagram_label = Signal::derive(move || {
        let n = data.with(|d| d.len());
        format!(
            "Chemins de flux : {n} chemins de la source vers la destination, par service. Survolez un chemin pour le suivre de bout en bout. La liste cachée qui suit donne le même accès au clavier."
        )
    });

    view! {
        <section
            class="page chemins"
            on:keydown=move |ev| {
                if ev.key() == "Escape" {
                    clear();
                }
            }
        >
            <div class="graphe__head">
                <h1>"Chemins de flux"</h1>
                <div class="chips" role="group" aria-label="Nombre de chemins affichés">
                    {PATHS_CHOICES.into_iter().map(count_chip).collect_view()}
                </div>
                <p class="graphe__legend">
                    {move || format!("Top {} chemins · Épaisseur = volume", app.state.with(|s| s.paths))}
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
                            <div class="sk-wrap" node_ref=wrap on:click=move |_| clear()>
                                <svg class="sk" role="img" aria-label=move || diagram_label.get()>
                                    {diagram}
                                </svg>
                                <ul class="sk-list" aria-label="Chemins de flux">
                                    {move || {
                                        let all = data.get();
                                        model
                                            .with(|m| m.refs.iter().map(|r| r.path).collect::<Vec<_>>())
                                            .into_iter()
                                            .filter_map(|i| all.get(i).map(|p| (i, p)))
                                            .map(|(i, p)| {
                                                let aria = vm::path_aria(p);
                                                let text = vm::path_detail(p).title;
                                                let is_sel = move || selected.get() == Some(i);
                                                view! {
                                                    <li>
                                                        <button
                                                            type="button"
                                                            class="sk-list__btn"
                                                            aria-label=aria
                                                            aria-pressed=move || is_sel().to_string()
                                                            on:focus=move |_| key_focus.set(Some(i))
                                                            on:blur=move |_| key_focus.set(None)
                                                            on:click=move |ev| {
                                                                ev.stop_propagation();
                                                                select.run(i);
                                                            }
                                                        >
                                                            {text}
                                                        </button>
                                                    </li>
                                                }
                                            })
                                            .collect_view()
                                    }}
                                </ul>
                            </div>
                            <SidePanel
                                top=top
                                eyebrow=eyebrow
                                detail=detail.clone()
                                href=href
                                on_open=open_host
                            />
                        </div>
                    }
                        .into_any()
                }
            }}
        </section>
    }
}
