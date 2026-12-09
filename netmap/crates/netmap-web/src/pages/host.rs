use super::Placeholder;
use leptos::prelude::*;
use leptos_router::hooks::use_params_map;

#[component]
pub fn HostPage() -> impl IntoView {
    let params = use_params_map();
    view! {
        <Placeholder title="Hôte">
            <span class="mono">{move || params.get().get("ip").unwrap_or_default()}</span>
        </Placeholder>
    }
}
