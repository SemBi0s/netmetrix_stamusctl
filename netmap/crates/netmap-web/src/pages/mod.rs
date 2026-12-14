pub mod alertes;
pub mod alertes_vm;
pub mod chemins;
pub mod ds_gallery;
pub mod graphe;
pub mod graphe_vm;
pub mod host;
pub mod host_vm;
pub mod networks;
pub mod networks_vm;
pub mod parametres;
pub mod parametres_vm;
pub mod paths_vm;
pub mod ports;
pub mod ports_vm;
pub mod reseaux;

use leptos::prelude::*;
use nmx_ds::Card;

/// Placeholder body shared by the not-yet-built pages.
#[component]
pub fn Placeholder(title: &'static str, children: Children) -> impl IntoView {
    view! {
        <section class="page">
            <h1>{title}</h1>
            <Card>{children()}</Card>
        </section>
    }
}
