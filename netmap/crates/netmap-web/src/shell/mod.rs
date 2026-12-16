pub mod common;
pub mod datasets;
pub mod health;
pub mod range;
pub mod search;
pub mod side_panel;
pub mod theme;
pub mod topbar;

use crate::state::ViewState;
use gloo_timers::callback::Interval;
use leptos::prelude::*;
use leptos_router::NavigateOptions;
use leptos_router::hooks::{use_location, use_navigate};

pub const BASE_PATH: &str = "/netmap";
pub const REFRESH_MS: u32 = 30_000;

/// Shared view state, injected by [`Shell`].
#[derive(Clone, Copy)]
pub struct AppCtx {
    pub state: RwSignal<ViewState>,
    /// Bumped every 30 s while the range is relative; pages refetch on change.
    pub tick: RwSignal<u32>,
    /// `(id, name)` of known replays, filled by the dataset picker.
    pub names: RwSignal<Vec<(String, String)>>,
    /// Latest `/alerts/summary`, polled with the health chip (30 s) and
    /// refreshed after each triage; feeds the nav badge and the Alertes KPIs.
    pub alerts: RwSignal<Option<crate::pages::alertes_vm::Summary>>,
    /// `NETMAP_COLD_AFTER_DAYS` from the last health poll; `None` while
    /// unknown or when the server does not pack (0).
    pub cold_after_days: RwSignal<Option<u32>>,
}

impl AppCtx {
    /// Display name of a dataset id (falls back to the id).
    pub fn dataset_name(&self, id: &str) -> String {
        self.names
            .with(|n| n.iter().find(|(i, _)| i == id).map(|(_, n)| n.clone()))
            .unwrap_or_else(|| id.to_string())
    }
}

pub fn use_app() -> AppCtx {
    expect_context::<AppCtx>()
}

/// Route path relative to the router base (`/graphe`, `/hotes/10.0.0.1`).
pub fn relative_path(pathname: &str) -> String {
    let p = pathname.strip_prefix(BASE_PATH).unwrap_or(pathname);
    if p.is_empty() { "/".into() } else { p.into() }
}

/// Filter and selection changes replace the history entry; opening or leaving
/// a network group pushes one.
pub fn replace_history(old: &ViewState, new: &ViewState) -> bool {
    old.group == new.group
}

/// Top bar + page area; keeps `ViewState` and the URL query in sync.
#[component]
pub fn Shell(children: Children) -> impl IntoView {
    let location = use_location();
    let navigate = use_navigate();
    let state = RwSignal::new(ViewState::from_query(&location.search.get_untracked()));
    let tick = RwSignal::new(0u32);
    provide_context(AppCtx {
        state,
        tick,
        names: RwSignal::new(Vec::new()),
        alerts: RwSignal::new(None),
        cold_after_days: RwSignal::new(None),
    });

    // URL -> state (back/forward, pasted links).
    Effect::new(move |_| {
        let from_url = ViewState::from_query(&location.search.get());
        if from_url != state.get_untracked() {
            state.set(from_url);
        }
    });

    // state -> URL (replace, keeps the current page; opening or leaving a
    // network group is a history entry so Back works).
    {
        let navigate = navigate.clone();
        Effect::new(move |_| {
            let new = state.get();
            let q = new.to_query();
            let old = ViewState::from_query(&location.search.get_untracked());
            let current = old.to_query();
            if q != current {
                let path = relative_path(&location.pathname.get_untracked());
                let url = if q.is_empty() {
                    path
                } else {
                    format!("{path}?{q}")
                };
                navigate(
                    &url,
                    NavigateOptions {
                        replace: replace_history(&old, &new),
                        ..Default::default()
                    },
                );
            }
        });
    }

    // 30 s auto-refresh, relative ranges only (the Alertes page ignores a
    // replay's window, so it keeps refreshing then).
    Interval::new(REFRESH_MS, move || {
        let st = state.get_untracked();
        let on = if relative_path(&location.pathname.get_untracked()).starts_with("/alertes") {
            crate::pages::alertes_vm::page_auto_refresh(&st)
        } else {
            st.auto_refresh()
        };
        if on {
            tick.update(|t| *t = t.wrapping_add(1));
        }
    })
    .forget();

    view! {
        <topbar::TopBar />
        <main class="app-main">{children()}</main>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_group_changes_push_history() {
        let a = ViewState::default();
        let b = ViewState {
            group: Some("internet".into()),
            ..a.clone()
        };
        assert!(replace_history(&a, &a));
        assert!(!replace_history(&a, &b), "open a group: push");
        assert!(!replace_history(&b, &a), "leave it: push");
        let c = ViewState {
            proto: Some("TCP".into()),
            ..b.clone()
        };
        assert!(replace_history(&b, &c), "a filter inside a group: replace");
    }
}
