use super::badge::{Badge, BadgeVariant, Tone};
use leptos::prelude::*;
use leptos::wasm_bindgen::JsCast;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabItem {
    pub id: String,
    pub label: String,
    pub count: Option<u32>,
}

/// A tab badge's live `(count, spoken label)`, `None` to hide it.
pub type TabBadge = Signal<Option<(u64, String)>>;

/// - `badge`: `(tab id, (count, spoken label))`: a live count shown as a
///   solid critical badge on that tab (read as its label), hidden while `None`.
#[component]
pub fn Tabs(
    items: Vec<TabItem>,
    value: RwSignal<String>,
    #[prop(optional)] badge: Option<(String, TabBadge)>,
) -> impl IntoView {
    let ids: Vec<String> = items.iter().map(|i| i.id.clone()).collect();
    let on_keydown = move |ev: leptos::ev::KeyboardEvent| {
        let n = ids.len();
        if n == 0 {
            return;
        }
        let cur = ids
            .iter()
            .position(|i| *i == value.get_untracked())
            .unwrap_or(0);
        let next = match ev.key().as_str() {
            "ArrowRight" => (cur + 1) % n,
            "ArrowLeft" => (cur + n - 1) % n,
            "Home" => 0,
            "End" => n - 1,
            _ => return,
        };
        ev.prevent_default();
        value.set(ids[next].clone());
        if let Some(el) = document()
            .get_element_by_id(&format!("nmx-tab-{}", ids[next]))
            .and_then(|e| e.dyn_into::<leptos::web_sys::HtmlElement>().ok())
        {
            let _ = el.focus();
        }
    };
    view! {
        <div class="nmx-tabs" role="tablist" on:keydown=on_keydown>
            {items
                .into_iter()
                .map(|it| {
                    let id = it.id.clone();
                    let id2 = it.id.clone();
                    let id3 = it.id.clone();
                    let on = move || value.get() == id;
                    let live = badge
                        .as_ref()
                        .filter(|(b, _)| *b == it.id)
                        .map(|(_, n)| *n)
                        .map(|n| {
                            move || {
                                n.get().map(|(n, label)| {
                                    view! {
                                        <span role="img" aria-label=label>
                                            <Badge tone=Tone::Crit variant=BadgeVariant::Solid>
                                                {n.to_string()}
                                            </Badge>
                                        </span>
                                    }
                                })
                            }
                        });
                    view! {
                        <button
                            type="button"
                            role="tab"
                            id=format!("nmx-tab-{}", it.id)
                            class="nmx-tabs__tab"
                            class:nmx-tabs__tab--on=on.clone()
                            aria-selected={
                                let id = id2.clone();
                                move || (value.get() == id).to_string()
                            }
                            tabindex=move || if value.get() == id3 { "0" } else { "-1" }
                            on:click=move |_| value.set(id2.clone())
                        >
                            {it.label}
                            {it.count.map(|c| view! { <span class="nmx-tabs__count">{c}</span> })}
                            {live}
                            <span class="nmx-tabs__bar"></span>
                        </button>
                    }
                })
                .collect_view()}
        </div>
    }
}
