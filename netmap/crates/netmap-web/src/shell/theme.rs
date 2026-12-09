use gloo_storage::{LocalStorage, Storage};
use leptos::prelude::*;
use nmx_ds::Switch;

const KEY: &str = "netmap-theme";

fn apply(dark: bool) {
    if let Some(root) = document().document_element() {
        let _ = if dark {
            root.set_attribute("data-theme", "dark")
        } else {
            root.remove_attribute("data-theme")
        };
    }
}

#[component]
pub fn ThemeSwitch() -> impl IntoView {
    let dark = RwSignal::new(LocalStorage::get::<String>(KEY).is_ok_and(|v| v == "dark"));
    Effect::new(move |_| {
        let d = dark.get();
        apply(d);
        let _ = LocalStorage::set(KEY, if d { "dark" } else { "light" });
    });
    view! { <Switch checked=dark label="Thème sombre" /> }
}
