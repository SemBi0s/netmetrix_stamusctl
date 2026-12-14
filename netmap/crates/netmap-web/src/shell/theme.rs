use leptos::prelude::*;
use nmx_ds::Switch;

const KEY: &str = "netmap-theme";

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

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
    // Raw string (not JSON) so the inline script in index.html reads the same value.
    let dark = RwSignal::new(
        storage()
            .and_then(|s| s.get_item(KEY).ok().flatten())
            .is_some_and(|v| v == "dark"),
    );
    Effect::new(move |_| {
        let d = dark.get();
        apply(d);
        if let Some(s) = storage() {
            let _ = s.set_item(KEY, if d { "dark" } else { "light" });
        }
    });
    view! { <Switch checked=dark label="Thème sombre" /> }
}
