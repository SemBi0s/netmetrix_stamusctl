use leptos::prelude::*;
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT_ID: AtomicU32 = AtomicU32::new(0);

pub(crate) fn auto_id(prefix: &str) -> String {
    format!("{prefix}-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed))
}

#[component]
pub fn Input(
    #[prop(optional, into)] label: Option<String>,
    #[prop(optional, into)] placeholder: Option<String>,
    value: RwSignal<String>,
    #[prop(optional)] icon_left: Option<AnyView>,
    #[prop(optional, into)] helper: Option<String>,
    #[prop(into, optional)] error: Signal<Option<String>>,
    #[prop(into, optional)] disabled: Signal<bool>,
    #[prop(optional, into)] id: Option<String>,
) -> impl IntoView {
    let id = id.unwrap_or_else(|| auto_id("nmx-input"));
    let invalid = move || error.get().is_some();
    let helper_id = format!("{id}-msg");
    let describedby = helper_id.clone();
    let has_helper = helper.is_some();
    view! {
        <div class="nmx-field">
            {label.map(|l| view! { <label class="nmx-field__label" for=id.clone()>{l}</label> })}
            <div
                class="nmx-field__box"
                class:nmx-field__box--error=invalid
                class:nmx-field__box--disabled=move || disabled.get()
            >
                {icon_left.map(|i| view! { <span class="nmx-field__icon">{i}</span> })}
                <input
                    id=id
                    class="nmx-field__input"
                    type="text"
                    placeholder=placeholder
                    prop:value=move || value.get()
                    on:input=move |ev| value.set(event_target_value(&ev))
                    disabled=move || disabled.get()
                    aria-invalid=move || invalid().then_some("true")
                    aria-describedby=move || (invalid() || has_helper).then(|| describedby.clone())
                />
            </div>
            {move || match (error.get(), helper.clone()) {
                (Some(e), _) => Some(view! {
                    <span id=helper_id.clone() class="nmx-field__msg nmx-field__msg--error">{e}</span>
                }),
                (None, Some(h)) => Some(view! {
                    <span id=helper_id.clone() class="nmx-field__msg">{h}</span>
                }),
                _ => None,
            }}
        </div>
    }
}
