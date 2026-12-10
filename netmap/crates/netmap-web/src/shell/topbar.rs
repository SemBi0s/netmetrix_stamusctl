use super::{
    datasets::DatasetPicker, health::HealthChip, range::RangeChips, relative_path,
    search::SearchBox, theme::ThemeSwitch, use_app,
};
use crate::state::LIVE;
use leptos::prelude::*;
use leptos_router::hooks::{use_location, use_navigate};
use nmx_ds::{Badge, TabItem, Tabs, Tone};

pub const TABS: [(&str, &str); 4] = [
    ("graphe", "Graphe"),
    ("reseaux", "Réseaux"),
    ("chemins", "Chemins de flux"),
    ("ports", "Ports et protocoles"),
];

/// Clicking the tab of the page you are already on resets it: on "Réseaux" it
/// leaves the drilled group. `prev` is the tab value before this run; a tab
/// that changed because the URL changed (Back, links) is not a click.
pub fn tab_click_resets_group(prev: Option<&str>, tab: &str, path_tab: &str) -> bool {
    tab == "reseaux" && prev == Some(tab) && path_tab == tab
}

/// Tab id for a route path, `""` when the path is not a tab (host page, 404).
pub fn tab_for_path(path: &str) -> String {
    let seg = path.trim_start_matches('/').split('/').next().unwrap_or("");
    TABS.iter()
        .find(|(id, _)| *id == seg)
        .map(|(id, _)| id.to_string())
        .unwrap_or_default()
}

#[component]
pub fn TopBar() -> impl IntoView {
    let app = use_app();
    let location = use_location();
    let navigate = use_navigate();

    let tab = RwSignal::new(tab_for_path(&relative_path(
        &location.pathname.get_untracked(),
    )));
    // path -> tab
    Effect::new(move |_| {
        let t = tab_for_path(&relative_path(&location.pathname.get()));
        if t != tab.get_untracked() {
            tab.set(t);
        }
    });
    // tab click -> path (keeps the query)
    Effect::new(move |prev: Option<String>| {
        let t = tab.get();
        let here = tab_for_path(&relative_path(&location.pathname.get_untracked()));
        if tab_click_resets_group(prev.as_deref(), &t, &here)
            && app.state.with_untracked(|s| s.group.is_some())
        {
            app.state.update(|s| {
                s.group = None;
                s.selected = None;
            });
        }
        if t.is_empty() || t == here {
            return t;
        }
        let q = app.state.get_untracked().for_page(&t).to_query();
        navigate(
            &if q.is_empty() {
                format!("/{t}")
            } else {
                format!("/{t}?{q}")
            },
            Default::default(),
        );
        t
    });

    let items: Vec<TabItem> = TABS
        .iter()
        .map(|(id, label)| TabItem {
            id: (*id).into(),
            label: (*label).into(),
            count: None,
        })
        .collect();

    let replay_name = Memo::new(move |_| {
        let ds = app.state.get().dataset;
        let names = app.names.get();
        (ds != LIVE).then(|| {
            names
                .iter()
                .find(|(i, _)| *i == ds)
                .map(|(_, n)| n.clone())
                .unwrap_or(ds)
        })
    });

    view! {
        <header class="topbar">
            <div class="topbar__row">
                <a class="topbar__brand" href="/netmap/graphe">
                    <img src="/netmap/assets/netmetrix-mark.png" alt="" width="28" height="28" />
                    <span>"Netmetrix · Carte réseau"</span>
                </a>
                <Tabs items=items value=tab />
                <div class="topbar__spacer"></div>
                <SearchBox />
                <ThemeSwitch />
            </div>
            <div class="topbar__row topbar__row--sub">
                <RangeChips />
                <DatasetPicker />
                {move || {
                    replay_name
                        .get()
                        .map(|name| {
                            view! { <Badge tone=Tone::Info>{format!("Rejeu : {name}")}</Badge> }
                        })
                }}
                <div class="topbar__spacer"></div>
                <HealthChip />
            </div>
        </header>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_for_path_maps_routes() {
        assert_eq!(tab_for_path("/graphe"), "graphe");
        assert_eq!(tab_for_path("/ports"), "ports");
        assert_eq!(tab_for_path("/hotes/10.0.0.1"), "");
        assert_eq!(tab_for_path("/"), "");
    }

    #[test]
    fn clicking_the_current_networks_tab_resets_it() {
        assert!(tab_click_resets_group(
            Some("reseaux"),
            "reseaux",
            "reseaux"
        ));
        assert!(
            !tab_click_resets_group(None, "reseaux", "reseaux"),
            "first run"
        );
        assert!(
            !tab_click_resets_group(Some("graphe"), "reseaux", "reseaux"),
            "Back or a link changed the tab"
        );
        assert!(!tab_click_resets_group(Some("graphe"), "graphe", "graphe"));
    }
}
