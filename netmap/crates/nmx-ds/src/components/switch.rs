use super::input::auto_id;
use leptos::prelude::*;

#[component]
pub fn Switch(
    checked: RwSignal<bool>,
    #[prop(optional, into)] label: Option<String>,
    #[prop(into, optional)] disabled: Signal<bool>,
    #[prop(optional, into)] id: Option<String>,
    /// Id of an element that describes the switch (`aria-describedby`).
    #[prop(into, optional)]
    described_by: Signal<Option<String>>,
) -> impl IntoView {
    let id = id.unwrap_or_else(|| auto_id("nmx-switch"));
    view! {
        <label class="nmx-switch" class:nmx-switch--disabled=move || disabled.get() for=id.clone()>
            <button
                id=id.clone()
                type="button"
                role="switch"
                class="nmx-switch__track"
                class:nmx-switch__track--on=move || checked.get()
                aria-checked=move || checked.get().to_string()
                aria-describedby=move || described_by.get()
                disabled=move || disabled.get()
                on:click=move |_| checked.update(|c| *c = !*c)
                on:keydown=move |ev| {
                    // Native buttons toggle on Space/Enter via click; this guards
                    // environments that swallow the synthetic click.
                    if ev.key() == "Enter" {
                        ev.prevent_default();
                        checked.update(|c| *c = !*c);
                    }
                }
            >
                <span class="nmx-switch__thumb"></span>
            </button>
            {label.map(|l| view! { <span class="nmx-switch__label">{l}</span> })}
        </label>
    }
}
