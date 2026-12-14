use super::use_app;
use crate::api;
use crate::i18n::fmt_time_local;
use crate::state::{Dur, LIVE, RangeSel};
use leptos::prelude::*;
use netmap_types::{Dataset, DatasetKind};
use nmx_ds::{Badge, BadgeVariant, Button, ButtonVariant, Size, Tone};

/// `disabled`: shown as "Direct", not openable, with a tooltip saying why
/// (the Alertes page: alerts are live-only).
#[component]
pub fn DatasetPicker(#[prop(into, optional)] disabled: Signal<bool>) -> impl IntoView {
    let app = use_app();
    let open = RwSignal::new(false);
    let confirm = RwSignal::new(None::<String>);
    let error = RwSignal::new(None::<String>);
    let version = RwSignal::new(0u32);

    let list = LocalResource::new(move || {
        version.track();
        async move { api::get_plain::<Vec<Dataset>>("/datasets").await }
    });

    Effect::new(move |_| {
        if let Some(Ok(all)) = list.get() {
            app.names
                .set(all.into_iter().map(|d| (d.id, d.name)).collect());
        }
    });

    let choose = move |ds: Dataset| {
        app.state.update(|s| {
            if ds.kind == DatasetKind::Replay {
                s.dataset = ds.id.clone();
                if let (Some(from), Some(to)) = (ds.first_event, ds.last_event) {
                    s.range = RangeSel::Custom { from, to };
                }
            } else {
                s.dataset = LIVE.into();
                if matches!(s.range, RangeSel::Custom { .. }) {
                    s.range = RangeSel::Last(Dur::H1);
                }
            }
        });
        open.set(false);
    };

    let remove = move |id: String| {
        leptos::task::spawn_local(async move {
            match api::delete(&format!(
                "/datasets/{}",
                String::from(js_sys::encode_uri_component(&id))
            ))
            .await
            {
                Ok(()) => {
                    error.set(None);
                    if app.state.get_untracked().dataset == id {
                        app.state.update(|s| {
                            s.dataset = LIVE.into();
                            s.range = RangeSel::Last(Dur::H1);
                        });
                    }
                    version.update(|v| *v += 1);
                }
                Err(e) => error.set(Some(e.message())),
            }
            confirm.set(None);
        });
    };

    let current = move || {
        let id = app.state.get().dataset;
        app.names.track();
        if id == LIVE || disabled.get() {
            "Direct".to_string()
        } else {
            app.dataset_name(&id)
        }
    };

    view! {
        <div class="datasets">
            <button
                type="button"
                class="chip"
                class:chip--off=move || disabled.get()
                aria-haspopup="listbox"
                aria-expanded=move || open.get().to_string()
                aria-disabled=move || disabled.get().then_some("true")
                title=move || disabled.get().then_some(crate::pages::alertes_vm::LIVE_ONLY)
                on:click=move |_| {
                    if !disabled.get_untracked() {
                        open.update(|o| *o = !*o)
                    }
                }
            >
                {move || format!("Jeu de données : {}", current())}
            </button>
            <Show when=move || open.get() && !disabled.get()>
                <div class="popover popover--datasets" role="listbox" aria-label="Jeux de données">
                    <button type="button" class="dataset-row dataset-row__main" role="option"
                        on:click=move |_| choose(Dataset {
                            id: LIVE.into(),
                            kind: DatasetKind::Live,
                            name: "Direct".into(),
                            first_event: None,
                            last_event: None,
                            imported_at: chrono::Utc::now(),
                            flows: 0,
                        })>
                        "Direct"
                    </button>
                    {move || match list.get() {
                        None => view! { <p class="popover__note">"Chargement…"</p> }.into_any(),
                        Some(Err(e)) => view! { <p class="popover__error" role="alert">{e.message()}</p> }.into_any(),
                        Some(Ok(all)) => {
                            all.into_iter()
                                .filter(|d| d.kind == DatasetKind::Replay)
                                .map(|d| {
                                    let id = d.id.clone();
                                    let id2 = d.id.clone();
                                    let id3 = d.id.clone();
                                    let name = d.name.clone();
                                    let imported = fmt_time_local(d.imported_at);
                                    let asking = move || confirm.get().as_deref() == Some(id.as_str());
                                    view! {
                                        <div class="dataset-row">
                                            <button type="button" class="dataset-row__main" role="option"
                                                on:click=move |_| choose(d.clone())>
                                                <span class="dataset-row__name">
                                                    {name}
                                                    <span class="dataset-row__meta">
                                                        "Dernier import : "<span class="mono">{imported}</span>
                                                    </span>
                                                </span>
                                                <Badge variant=BadgeVariant::Soft tone=Tone::Info>"Rejeu"</Badge>
                                            </button>
                                            <Show
                                                when=asking.clone()
                                                fallback={
                                                    let id2 = id2.clone();
                                                    move || {
                                                        let id2 = id2.clone();
                                                        view! {
                                                            <Button size=Size::Sm variant=ButtonVariant::Ghost
                                                                on_click=Callback::new(move |_| confirm.set(Some(id2.clone())))>
                                                                "Supprimer"
                                                            </Button>
                                                        }
                                                    }
                                                }
                                            >
                                                <span class="dataset-row__confirm">
                                                    "Supprimer ce rejeu ?"
                                                    <Button size=Size::Sm variant=ButtonVariant::Danger
                                                        on_click=Callback::new({
                                                            let id3 = id3.clone();
                                                            move |_| remove(id3.clone())
                                                        })>
                                                        "Confirmer"
                                                    </Button>
                                                    <Button size=Size::Sm variant=ButtonVariant::Ghost
                                                        on_click=Callback::new(move |_| confirm.set(None))>
                                                        "Annuler"
                                                    </Button>
                                                </span>
                                            </Show>
                                        </div>
                                    }
                                })
                                .collect_view()
                                .into_any()
                        }
                    }}
                    {move || error.get().map(|e| view! { <p class="popover__error" role="alert">{e}</p> })}
                </div>
            </Show>
        </div>
    }
}
