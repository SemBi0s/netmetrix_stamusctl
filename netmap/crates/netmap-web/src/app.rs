use crate::pages::{
    alertes::AlertsPage, chemins::PathsPage, ds_gallery::DsGallery, graphe::GraphPage,
    host::HostPage, parametres::SettingsPage, ports::PortsPage, reseaux::NetworksPage,
};
use crate::shell::{Shell, common::NotFound};
use leptos::prelude::*;
use leptos_router::components::{Redirect, Route, Router, Routes};
use leptos_router::path;

#[component]
pub fn App() -> impl IntoView {
    view! {
        <Router base="/netmap">
            <Shell>
                <Routes fallback=NotFound>
                    <Route path=path!("/") view=|| view! { <Redirect path="/graphe" /> } />
                    <Route path=path!("/graphe") view=GraphPage />
                    <Route path=path!("/reseaux") view=NetworksPage />
                    <Route path=path!("/chemins") view=PathsPage />
                    <Route path=path!("/ports") view=PortsPage />
                    <Route path=path!("/hotes/:ip") view=HostPage />
                    // One route: opening or closing an alert's panel keeps
                    // the list, its filters and its selection mounted.
                    <Route path=path!("/alertes/:id?") view=AlertsPage />
                    <Route path=path!("/parametres") view=SettingsPage />
                    <Route path=path!("/_ds") view=DsGallery />
                </Routes>
            </Shell>
        </Router>
    }
}
