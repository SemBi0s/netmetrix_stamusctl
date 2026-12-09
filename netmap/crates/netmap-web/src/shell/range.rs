use super::use_app;
use crate::state::{Dur, RangeSel};
use chrono::{DateTime, Utc};
use leptos::prelude::*;
use nmx_ds::{Button, ButtonVariant, Size};

/// Parses a `datetime-local` value (browser-local time) into UTC.
fn parse_local(v: &str) -> Option<DateTime<Utc>> {
    if v.is_empty() {
        return None;
    }
    let ms = js_sys::Date::new(&v.into()).get_time();
    if ms.is_nan() {
        return None;
    }
    DateTime::from_timestamp_millis(ms as i64)
}

#[component]
pub fn RangeChips() -> impl IntoView {
    let app = use_app();
    let open = RwSignal::new(false);
    let from = RwSignal::new(String::new());
    let to = RwSignal::new(String::new());
    let invalid = RwSignal::new(false);

    let is_custom = move || matches!(app.state.get().range, RangeSel::Custom { .. });
    let apply = move |_| match (parse_local(&from.get()), parse_local(&to.get())) {
        (Some(f), Some(t)) if f < t => {
            invalid.set(false);
            app.state
                .update(|s| s.range = RangeSel::Custom { from: f, to: t });
            open.set(false);
        }
        _ => invalid.set(true),
    };

    view! {
        <div class="chips" role="group" aria-label="Période">
            {Dur::ALL
                .into_iter()
                .map(|d| {
                    let on = move || app.state.get().range == RangeSel::Last(d);
                    view! {
                        <button
                            type="button"
                            class="chip"
                            class:chip--on=on
                            aria-pressed=move || on().to_string()
                            on:click=move |_| {
                                open.set(false);
                                app.state.update(|s| s.range = RangeSel::Last(d));
                            }
                        >
                            {d.label()}
                        </button>
                    }
                })
                .collect_view()}
            <button
                type="button"
                class="chip"
                class:chip--on=is_custom
                aria-pressed=move || is_custom().to_string()
                aria-expanded=move || open.get().to_string()
                on:click=move |_| open.update(|o| *o = !*o)
            >
                "Personnalisé…"
            </button>
            <Show when=move || open.get()>
                <div class="popover popover--range" role="dialog" aria-label="Période personnalisée">
                    <label class="popover__field">
                        <span>"Début"</span>
                        <input type="datetime-local" prop:value=move || from.get()
                            on:input=move |ev| from.set(event_target_value(&ev)) />
                    </label>
                    <label class="popover__field">
                        <span>"Fin"</span>
                        <input type="datetime-local" prop:value=move || to.get()
                            on:input=move |ev| to.set(event_target_value(&ev)) />
                    </label>
                    <Show when=move || invalid.get()>
                        <p class="popover__error" role="alert">
                            "Indiquez un début et une fin, le début précédant la fin."
                        </p>
                    </Show>
                    <Button size=Size::Sm on_click=Callback::new(apply)>"Appliquer"</Button>
                    <Button
                        size=Size::Sm
                        variant=ButtonVariant::Ghost
                        on_click=Callback::new(move |_| open.set(false))
                    >
                        "Annuler"
                    </Button>
                </div>
            </Show>
        </div>
    }
}
