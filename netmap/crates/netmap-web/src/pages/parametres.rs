//! Paramètres page (`/parametres`): the baseline settings form (spec §7)
//! with inline validation, "Enregistrer" (`PUT /settings`, changed keys
//! only), "Rétablir les valeurs par défaut" (`DELETE /settings`, confirmed)
//! and the read-only facts. A saved change applies at once on the server;
//! the page then shows the server's answer.

use super::parametres_vm::{self as vm, FIELDS, Form};
use crate::api::{self, ApiError};
use crate::shell::{
    common::{ConfirmBar, ErrorBanner, LoadingBar, find_html, refocus_if_lost},
    use_app,
};
use leptos::prelude::*;
use netmap_types::{AlertKind, SettingsView};
use nmx_ds::{Button, ButtonVariant, Card, Input, Size, Switch};

/// Focus target once the control that had focus is gone or disabled.
const FORM: &str = ".parametres__form";

/// A server refusal: the field it names (if any), its text, and the form it
/// answered (the message goes once the form changes).
type Refusal = (Option<&'static str>, String, Form);

/// "Différente de la valeur par défaut" marker. In a field's label its
/// text is part of the name; beside a switch it has an `id` the switch
/// points to with `aria-describedby`.
fn dot(on: Signal<bool>, id: Option<String>) -> impl IntoView {
    move || {
        let id = id.clone();
        on.get().then(|| {
            view! {
                <span class="param-dot" id=id title="Différente de la valeur par défaut">
                    <span class="sr-only">" (différente de la valeur par défaut)"</span>
                </span>
            }
        })
    }
}

/// `aria-describedby` of a switch: its dot's id while the dot shows.
fn described(on: Signal<bool>, id: String) -> Signal<Option<String>> {
    Signal::derive(move || on.get().then(|| id.clone()))
}

#[component]
pub fn SettingsPage() -> impl IntoView {
    let app = use_app();
    let view_sig = RwSignal::new(None::<SettingsView>);
    let load_error = RwSignal::new(None::<String>);
    let nums: [RwSignal<String>; 8] = std::array::from_fn(|_| RwSignal::new(String::new()));
    let kinds: Vec<(AlertKind, RwSignal<bool>)> = AlertKind::ALL
        .into_iter()
        .map(|k| (k, RwSignal::new(true)))
        .collect();
    let kinds = StoredValue::new(kinds);
    let ipv6 = RwSignal::new(false);

    let form = Memo::new(move |_| Form {
        nums: nums.iter().map(|s| s.get()).collect(),
        enabled: kinds.with_value(|k| k.iter().map(|(k, s)| (*k, s.get())).collect()),
        new_host_ipv6: ipv6.get(),
    });
    let fill = move |f: Form| {
        for (s, t) in nums.iter().zip(f.nums) {
            s.set(t);
        }
        kinds.with_value(|k| {
            for (k, s) in k {
                s.set(f.enabled.get(k).copied().unwrap_or(true));
            }
        });
        ipv6.set(f.new_host_ipv6);
    };
    // The changes to send: `None` while a field is invalid.
    let changes = Memo::new(move |_| {
        view_sig.with(|v| {
            v.as_ref()
                .and_then(|v| form.with(|f| vm::patch(f, &v.values)))
        })
    });
    let dirty = Memo::new(move |_| changes.with(|c| c.as_ref().is_none_or(|m| !m.is_empty())));

    // The server's answer becomes the page: values, defaults and facts.
    let apply = move |v: SettingsView| {
        fill(Form::from_settings(&v.values));
        view_sig.set(Some(v));
    };

    let busy = RwSignal::new(false);
    // Bumped when a write ends: a read started before that is stale (a
    // slow refresh must not bring back the values a save just replaced).
    let written = StoredValue::new(0u32);
    // Facts (learning progress) follow the shell's refresh; the form is
    // refilled only while it holds no unsaved change. A read answered
    // while a write runs, or started before the last write ended, is
    // dropped (the write's answer wins).
    let res = LocalResource::new(move || {
        app.tick.track();
        let started = written.get_value();
        async move { (started, api::get_plain::<SettingsView>("/settings").await) }
    });
    Effect::new(move |_| match res.get() {
        None => {}
        Some((started, _)) if started != written.get_value() => {}
        Some((_, Ok(v))) => {
            load_error.set(None);
            if busy.get_untracked() || view_sig.with_untracked(|o| o.as_ref() == Some(&v)) {
                return;
            }
            let keep = view_sig.with_untracked(Option::is_some) && dirty.get_untracked();
            if keep {
                view_sig.set(Some(v));
            } else {
                apply(v);
            }
        }
        Some((_, Err(e))) => load_error.set(Some(e.message())),
    });

    let confirm = RwSignal::new(false);
    let notice = RwSignal::new(None::<String>);
    let refusal = RwSignal::new(None::<Refusal>);
    // A refusal shows while the form is the one the server answered.
    let refused = move || {
        refusal.with(|r| {
            r.as_ref()
                .filter(|r| form.with(|f| *f == r.2))
                .map(|r| (r.0, r.1.clone()))
        })
    };
    let failed = move |e: ApiError| {
        let m = e.message();
        refusal.set(Some((vm::error_field(&m), m, form.get_untracked())));
    };

    let save = move || {
        let Some(patch) = changes.get_untracked() else {
            return;
        };
        if patch.is_empty() || busy.get_untracked() {
            return;
        }
        busy.set(true);
        notice.set(None);
        leptos::task::spawn_local(async move {
            let body = serde_json::Value::Object(patch);
            match api::put_json::<_, SettingsView>("/settings", &body).await {
                Ok(v) => {
                    refusal.set(None);
                    apply(v);
                    notice.set(Some(
                        "Paramètres enregistrés : ils s'appliquent dès maintenant.".into(),
                    ));
                }
                Err(e) => failed(e),
            }
            written.update_value(|w| *w = w.wrapping_add(1));
            busy.set(false);
            refocus_if_lost(|| find_html(FORM));
        });
    };
    let reset = move || {
        confirm.set(false);
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        notice.set(None);
        leptos::task::spawn_local(async move {
            match api::delete_json::<SettingsView>("/settings").await {
                Ok(v) => {
                    refusal.set(None);
                    apply(v);
                    notice.set(Some("Valeurs par défaut rétablies.".into()));
                }
                Err(e) => failed(e),
            }
            written.update_value(|w| *w = w.wrapping_add(1));
            busy.set(false);
            refocus_if_lost(|| find_html(FORM));
        });
    };

    let loaded = Memo::new(move |_| view_sig.with(Option::is_some));
    let can_save = Signal::derive(move || {
        !busy.get() && changes.with(|c| c.as_ref().is_some_and(|m| !m.is_empty()))
    });
    // Something to forget: saved values, or unsaved edits.
    let can_reset = Signal::derive(move || {
        !busy.get()
            && (view_sig.with(|v| v.as_ref().is_some_and(|v| !v.saved.is_empty())) || dirty.get())
    });
    let general_error = move || refused().and_then(|(field, m)| field.is_none().then_some(m));

    let fields = move || {
        let defaults = view_sig.with_untracked(|v| v.as_ref().map(|v| v.defaults.clone()))?;
        let d = StoredValue::new(defaults.clone());
        let inputs = FIELDS
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let key = f.key;
                let id = format!("param-{key}");
                let error = Signal::derive(move || {
                    vm::parse_field(key, &nums[i].get()).err().or_else(|| {
                        refused().and_then(|(field, m)| (field == Some(key)).then_some(m))
                    })
                });
                let differs = Signal::derive(move || {
                    d.with_value(|d| form.with(|fm| vm::field_differs(fm, i, d)))
                });
                view! {
                    <div class="param-field">
                        <label class="nmx-field__label" for=id.clone()>
                            {f.label}
                            {dot(differs, None)}
                        </label>
                        <Input
                            id=id
                            value=nums[i]
                            error=error
                            helper=vm::default_hint(key, &defaults)
                        />
                    </div>
                }
            })
            .collect_view();
        let switches = kinds.with_value(|k| {
            k.iter()
                .map(|(kind, sig)| {
                    let kind = *kind;
                    let differs = Signal::derive(move || {
                        d.with_value(|d| form.with(|fm| vm::kind_differs(fm, kind, d)))
                    });
                    let id = format!("param-kind-{}", super::alertes_vm::kind_wire(kind));
                    let dot_id = format!("{id}-dot");
                    view! {
                        <div class="param-switch">
                            <Switch
                                checked=*sig
                                label=vm::switch_label(kind)
                                id=id
                                described_by=described(differs, dot_id.clone())
                            />
                            {dot(differs, Some(dot_id))}
                        </div>
                    }
                })
                .collect_view()
        });
        let ipv6_differs = Signal::derive(move || d.with_value(|d| ipv6.get() != d.new_host_ipv6));
        Some(view! {
            <form
                class="parametres__form"
                tabindex="-1"
                aria-label="Paramètres de la détection"
                on:submit=move |ev| {
                    ev.prevent_default();
                    save();
                }
            >
                <h2 class="eyebrow">"Seuils"</h2>
                <div class="parametres__grid">{inputs}</div>
                <h2 class="eyebrow eyebrow--detail">"Types d'alertes"</h2>
                <div class="parametres__switches" role="group" aria-label="Types d'alertes actifs">
                    {switches}
                </div>
                <div class="param-switch parametres__ipv6">
                    <Switch
                        checked=ipv6
                        label=vm::IPV6_LABEL
                        id="param-new_host_ipv6"
                        described_by=described(ipv6_differs, "param-new_host_ipv6-dot".into())
                    />
                    {dot(ipv6_differs, Some("param-new_host_ipv6-dot".into()))}
                </div>
                <p class="detail__hint parametres__legend">
                    <span class="param-dot" aria-hidden="true"></span>
                    " Valeur différente de la valeur par défaut"
                </p>
                {move || general_error().map(|m| view! { <ErrorBanner message=m /> })}
                <div class="parametres__actions">
                    <button
                        type="submit"
                        class="nmx-btn nmx-btn--primary nmx-btn--md"
                        disabled=move || !can_save.get()
                    >
                        "Enregistrer"
                    </button>
                    <Button
                        size=Size::Md
                        variant=ButtonVariant::Outline
                        disabled=Signal::derive(move || !can_reset.get())
                        on_click=Callback::new(move |_| confirm.set(true))
                    >
                        "Rétablir les valeurs par défaut"
                    </Button>
                    <Show when=move || confirm.get()>
                        <ConfirmBar
                            label="Confirmer le retour aux valeurs par défaut"
                            text=Signal::derive(|| {
                                "Rétablir toutes les valeurs par défaut ? Les valeurs enregistrées seront oubliées."
                                    .to_string()
                            })
                            busy=busy
                            on_confirm=Callback::new(move |_| reset())
                            on_cancel=Callback::new(move |_| confirm.set(false))
                        />
                    </Show>
                </div>
                // Mounted empty so the text change is announced.
                <p class="alertes__note" role="status">{move || notice.get()}</p>
            </form>
        })
    };

    let facts = move || {
        view_sig.with(|v| {
            v.as_ref().map(|v| {
                vm::facts(&v.facts)
                    .into_iter()
                    .map(|(k, val)| view! { <dt>{k}</dt><dd>{val}</dd> })
                    .collect_view()
            })
        })
    };

    view! {
        <section class="page parametres">
            <div class="graphe__head">
                <h1>"Paramètres"</h1>
                <p class="graphe__legend">"Détection des écarts à la ligne de base du trafic direct"</p>
            </div>
            {move || load_error.get().map(|m| view! { <ErrorBanner message=m /> })}
            {move || (!loaded.get() && load_error.with(Option::is_none)).then(|| view! { <LoadingBar no_cold_note=true /> })}
            <Show when=move || loaded.get()>
                <div class="parametres__layout">
                    <Card padding="16px">{fields}</Card>
                    <Card padding="16px">
                        <h2 class="eyebrow">"État de la ligne de base"</h2>
                        <dl class="detail__list">{facts}</dl>
                        <p class="detail__hint">
                            "Les durées de conservation des flux sont fixées par la configuration du service ; elles ne se modifient pas ici."
                        </p>
                    </Card>
                </div>
            </Show>
        </section>
    }
}
