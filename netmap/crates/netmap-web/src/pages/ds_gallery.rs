//! Design-system gallery, mounted at `/_ds` only with the `dev-gallery` feature.

use leptos::prelude::*;

#[cfg(not(feature = "dev-gallery"))]
#[component]
pub fn DsGallery() -> impl IntoView {
    view! { <crate::shell::common::NotFound /> }
}

#[cfg(feature = "dev-gallery")]
#[component]
pub fn DsGallery() -> impl IntoView {
    use nmx_ds::*;
    let name = RwSignal::new(String::new());
    let on = RwSignal::new(true);
    let tab = RwSignal::new("a".to_string());
    let tabs = vec![
        TabItem {
            id: "a".into(),
            label: "Premier".into(),
            count: Some(3),
        },
        TabItem {
            id: "b".into(),
            label: "Second".into(),
            count: None,
        },
    ];
    view! {
        <section class="page gallery">
            <h1>"Design system"</h1>
            <Card>
                <h2>"Button"</h2>
                <div class="gallery__row">
                    <Button>"Primaire"</Button>
                    <Button variant=ButtonVariant::Secondary>"Secondaire"</Button>
                    <Button variant=ButtonVariant::Outline>"Contour"</Button>
                    <Button variant=ButtonVariant::Ghost>"Discret"</Button>
                    <Button variant=ButtonVariant::Danger>"Supprimer"</Button>
                </div>
            </Card>
            <Card>
                <h2>"Badge"</h2>
                <div class="gallery__row">
                    <Badge>"Neutre"</Badge>
                    <Badge tone=Tone::Accent>"Accent"</Badge>
                    <Badge tone=Tone::Ok dot=true>"Opérationnel"</Badge>
                    <Badge tone=Tone::Warn dot=true>"Dégradé"</Badge>
                    <Badge tone=Tone::Crit dot=true>"Critique"</Badge>
                    <Badge tone=Tone::Info>"Rejeu : capture.json"</Badge>
                </div>
            </Card>
            <Card elevation=Elevation::Md accent=true>
                <h2>"Card"</h2>
                <p>"Carte avec accent et élévation moyenne."</p>
            </Card>
            <Card>
                <h2>"MetricStat"</h2>
                <MetricStat label="Volume" value="1,72 Go" />
            </Card>
            <Card>
                <h2>"StatusDot"</h2>
                <div class="gallery__row">
                    <StatusDot status=Status::Ok label="Opérationnel" />
                    <StatusDot status=Status::Warn label="Dégradé" />
                    <StatusDot status=Status::Crit label="Critique" />
                </div>
            </Card>
            <Card>
                <h2>"Input"</h2>
                <Input value=name label="Nom" placeholder="Saisir un nom" helper="Aide contextuelle" />
            </Card>
            <Card>
                <h2>"Switch"</h2>
                <Switch checked=on label="Thème sombre" />
            </Card>
            <Card>
                <h2>"Tabs"</h2>
                <Tabs items=tabs value=tab />
            </Card>
            <GraphFixture />
            <NetworksFixture />
            <PathsFixture />
            <PortsFixture />
            <HostFixture />
            <TestGraph />
        </section>
    }
}

/// "Graphe de test": 2 000 random hosts, ~4 000 links, seeded, to check
/// GraphView by hand (pan/zoom fps, layout in the worker, hover, drag).
#[cfg(feature = "dev-gallery")]
#[component]
fn TestGraph() -> impl IntoView {
    use crate::canvas::model::demo_graph;
    use crate::canvas::{GraphView, HoverInfo, HoverKind};
    use crate::i18n::fmt_count;
    use nmx_ds::*;

    const NODES: usize = 2000;
    const EDGES: usize = 4000;
    let seed = RwSignal::new(1u64);
    let data = Memo::new(move |_| demo_graph(NODES, EDGES, seed.get()));
    let key = Signal::derive(move || format!("ds-test-{}", seed.get()));
    let hover = RwSignal::new(None::<HoverInfo>);
    let selected = RwSignal::new(None::<String>);
    let on_hover = Callback::new(move |h| hover.set(h));
    let on_select = Callback::new(move |id: Option<String>| selected.set(id));
    let regenerate = Callback::new(move |_| seed.update(|s| *s += 1));
    let forget = Callback::new(move |_| {
        if let Some(st) = window().local_storage().ok().flatten() {
            let _ = st.remove_item(&crate::canvas::store::storage_key(&key.get_untracked()));
        }
    });

    view! {
        <Card>
            <h2>"Graphe de test"</h2>
            <p>
                <span class="mono">{fmt_count(NODES as u64)}</span>
                " hôtes · "
                <span class="mono">{move || fmt_count(data.with(|g| g.edges.len() as u64))}</span>
                " liens · graine "
                <span class="mono">{move || seed.get()}</span>
            </p>
            <div class="gallery__row">
                <Button variant=ButtonVariant::Secondary size=Size::Sm on_click=regenerate>
                    "Régénérer"
                </Button>
                <Button variant=ButtonVariant::Ghost size=Size::Sm on_click=forget>
                    "Oublier les positions"
                </Button>
            </div>
            <GraphView
                data=data
                cache_key=key
                on_select=on_select
                on_hover=on_hover
                selected=selected
            />
            <p class="gallery__readout">
                "Survol : "
                <span class="mono">
                    {move || match hover.get() {
                        None => "aucun".to_string(),
                        Some(h) => {
                            let kind = match h.kind {
                                HoverKind::Node => "hôte",
                                HoverKind::Edge => "lien",
                            };
                            format!("{kind} {} ({:.0}, {:.0})", h.id, h.x, h.y)
                        }
                    }}
                </span>
                " · Sélection : "
                <span class="mono">{move || selected.get().unwrap_or_else(|| "aucune".into())}</span>
            </p>
        </Card>
    }
}

/// The full Graph page fed by a fixture (no network), to eyeball layout,
/// ranks, alert word, detail and keyboard path.
#[cfg(feature = "dev-gallery")]
#[component]
fn GraphFixture() -> impl IntoView {
    use super::graphe::{GraphDashboard, Phase};
    use super::graphe_vm::fixture;
    let (g, top) = fixture();
    view! {
        <h2>"Page Graphe (jeu de test)"</h2>
        <GraphDashboard
            data=Signal::stored(g)
            top=Signal::stored(top)
            phase=Signal::stored(Phase::Ready)
            error=Signal::stored(None::<String>)
        />
    }
}

/// The full Networks page fed by a fixture (no network): overview, drill-down
/// through `?g=`, breadcrumb, lists and keyboard path.
#[cfg(feature = "dev-gallery")]
#[component]
fn NetworksFixture() -> impl IntoView {
    use super::graphe::Phase;
    use super::networks::NetworksDashboard;
    use super::networks_vm::{fixture, fixture_drill};
    use crate::shell::use_app;
    let app = use_app();
    let f = fixture();
    let drill = Signal::derive(move || {
        app.state
            .with(|s| s.group.clone())
            .map(|g| fixture_drill(&g))
    });
    view! {
        <h2>"Page Réseaux (jeu de test)"</h2>
        <NetworksDashboard
            data=Signal::stored(f.overview)
            top=Signal::stored(f.top)
            drill=drill
            phase=Signal::stored(Phase::Ready)
            error=Signal::stored(None::<String>)
        />
    }
}

/// The full Flow paths page fed by a fixture (no network): Sankey, hover and
/// keyboard highlight, detail, folded nodes and an IPv6 source.
#[cfg(feature = "dev-gallery")]
#[component]
fn PathsFixture() -> impl IntoView {
    use super::chemins::PathsDashboard;
    use super::graphe::Phase;
    use super::paths_vm::fixture;
    let (paths, top) = fixture();
    view! {
        <h2>"Page Chemins de flux (jeu de test)"</h2>
        <PathsDashboard
            data=Signal::stored(paths)
            top=Signal::stored(top)
            phase=Signal::stored(Phase::Ready)
            error=Signal::stored(None::<String>)
        />
    }
}

/// The full Ports page fed by a fixture (no network): KPIs, bars, table with
/// the `ps`/`pd` keys, detail and heatmap.
#[cfg(feature = "dev-gallery")]
#[component]
fn PortsFixture() -> impl IntoView {
    use super::ports::PortsDashboard;
    use super::ports_vm::fixture;
    use crate::shell::use_app;
    let app = use_app();
    let f = fixture();
    let talkers = Signal::derive(move || {
        let k = app.state.with(|s| s.port_detail.clone());
        Some((k, f.talkers.clone()))
    });
    let f = fixture();
    view! {
        <h2>"Page Ports et protocoles (jeu de test)"</h2>
        <PortsDashboard
            kpis=Signal::stored(Some(f.kpis))
            protos=Signal::stored(Some(f.protos))
            ports=Signal::stored(Some(f.ports))
            talkers=talkers
            heat=Signal::stored(Some(f.heat))
            errors=Signal::stored(Vec::<String>::new())
        />
    }
}

/// The full Host page fed by a fixture (no network): every card filled, the
/// raw-retention variant, and the unknown-host state.
#[cfg(feature = "dev-gallery")]
#[component]
fn HostFixture() -> impl IntoView {
    use super::host::{HostDashboard, HostData, More};
    use super::host_vm::{FIXTURE_IP, FlowsList, Listing, Load, fixture};
    let noop = Callback::new(|_: super::host::Res| {});
    fn raw<T: serde::Serialize>(v: T) -> Signal<Load<serde_json::Value>> {
        Signal::stored(Load::Ready(serde_json::to_value(v).unwrap()))
    }
    fn lst<T: serde::Serialize>(notice: bool, v: T) -> Signal<Load<serde_json::Value>> {
        raw(if notice {
            serde_json::json!({"retained_days": 30})
        } else {
            serde_json::to_value(v).unwrap()
        })
    }
    let build = |notice: bool, unknown: bool| {
        let f = fixture();
        let flows = if notice {
            FlowsList::first("raw".into(), Listing::Raw(30))
        } else {
            f.flows
        };
        let summary = if unknown {
            Load::NotFound
        } else {
            Load::Ready(f.summary)
        };
        HostData {
            summary: Signal::stored(summary),
            timeline: raw(f.timeline),
            neighbours: raw(f.neighbours),
            peers: lst(notice, f.peers),
            services: lst(notice, f.services),
            names: lst(notice, f.names),
            alerts: lst(notice, f.alerts),
            files: lst(notice, f.files),
            baseline: Signal::stored(Load::NotFound),
            flows: Signal::stored(Load::Ready(flows)),
            more: Signal::stored(More::Idle),
            retry: noop,
            load_more: Callback::new(|_| {}),
        }
    };
    view! {
        <h2>"Page Hôte (jeu de test)"</h2>
        <HostDashboard ip=FIXTURE_IP.to_string() data=build(false, false) />
        <h2>"Page Hôte : détail non conservé"</h2>
        <HostDashboard ip=FIXTURE_IP.to_string() data=build(true, false) />
        <h2>"Page Hôte : hôte inconnu"</h2>
        <HostDashboard ip="203.0.113.9".to_string() data=build(false, true) />
    }
}
