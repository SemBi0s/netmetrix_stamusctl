//! "Voisins": the compact graph of the host and its peers; a click opens that host.

use super::{Raw, Res, loaded, none_line, phase_raw};
use crate::canvas::GraphView;
use crate::pages::graphe::Phase;
use crate::pages::graphe_vm::{Pick, classify_pick};
use crate::pages::host_vm::{self as vm, Load};
use crate::shell::use_app;
use leptos::prelude::*;
use leptos_router::hooks::use_navigate;
use netmap_types::GraphResponse;

#[component]
pub fn NeighboursCard(ip: String, neighbours: Signal<Raw>, retry: Callback<Res>) -> impl IntoView {
    let app = use_app();
    let navigate = use_navigate();
    let here = ip.clone();
    let on_select = Callback::new(move |id: Option<String>| {
        if let Some(Pick::Host(target)) = id.as_deref().map(classify_pick)
            && target != here
        {
            navigate(
                &vm::host_path(&target, &app.state.get_untracked()),
                Default::default(),
            );
        }
    });
    let data = Memo::new(
        move |_| match neighbours.get().and_then(vm::decode::<GraphResponse>) {
            Load::Ready(g) => g,
            _ => GraphResponse {
                nodes: vec![],
                edges: vec![],
                ..Default::default()
            },
        },
    );
    let key = Memo::new(move |_| vm::neighbours_cache_key(&ip, &app.state.get()));
    // The host alone is not a graph: need at least one neighbour.
    let phase =
        Memo::new(move |_| phase_raw(&neighbours.get(), |g: &GraphResponse| g.nodes.len() < 2));
    view! {
        {move || match phase.get() {
            Phase::Ready => {
                view! {
                    <GraphView
                        data=data
                        cache_key=key
                        on_select=on_select
                        on_hover=Callback::new(|_| {})
                        compact=true
                    />
                }
                    .into_any()
            }
            Phase::Empty => none_line("Aucun voisin sur cette période."),
            _ => loaded(neighbours.get_untracked(), Res::Neighbours, retry, |_| ().into_any()),
        }}
    }
}
