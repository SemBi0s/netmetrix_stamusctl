//! Alertes page (`/alertes`, `/alertes/:id`): learning banner, KPIs,
//! filters, the alert table with bulk triage, and the side panel of one
//! alert (a child route, so the list and its selection stay mounted).

use super::alertes_vm as vm;
use super::graphe_vm::fetch_state;
use super::host::{host_click, link_state};
use crate::api;
use crate::shell::{
    common::{EmptyState, ErrorBanner, LoadingBar},
    relative_path,
    topbar::refresh_alerts,
    use_app,
};
use leptos::prelude::*;
use leptos_router::hooks::{use_location, use_navigate};
use netmap_types::{Alert, AlertKind, AlertPage, AlertStatus, BulkResult};
use nmx_ds::{Button, ButtonVariant, Card, Input, MetricStat, Size};
use wasm_bindgen::JsCast;

/// Shared by the list and the panel.
#[derive(Clone, Copy)]
struct AlertsCtx {
    /// Bumped after a triage: the list, the counts and the panel refetch.
    version: RwSignal<u32>,
    /// The shell's summary (badge, KPIs), refreshed at once after a triage.
    summary: RwSignal<Option<vm::Summary>>,
}

impl AlertsCtx {
    fn changed(self) {
        self.version.update(|v| *v = v.wrapping_add(1));
        refresh_alerts(self.summary);
    }
}

/// `/alertes/<id>` -> `id`.
fn open_id(pathname: &str) -> Option<i64> {
    relative_path(pathname)
        .strip_prefix("/alertes/")?
        .parse()
        .ok()
}

fn element(ev: &leptos::ev::Event) -> Option<web_sys::Element> {
    ev.target()?.dyn_into::<web_sys::Element>().ok()
}

fn has(el: &web_sys::Element, sel: &str) -> bool {
    el.closest(sel).ok().flatten().is_some()
}

fn set_prop(el: &web_sys::Element, name: &str, on: bool) {
    let _ = js_sys::Reflect::set(el, &name.into(), &on.into());
}

/// Inline confirmation (`alertdialog`): focus goes to "Confirmer" when it
/// opens, Escape or "Annuler" cancels, and focus returns to the control that
/// opened it.
#[component]
fn ConfirmBar(
    #[prop(into)] text: Signal<String>,
    #[prop(into)] busy: Signal<bool>,
    on_confirm: Callback<()>,
    on_cancel: Callback<()>,
) -> impl IntoView {
    let trigger = send_wrapper::SendWrapper::new(document().active_element());
    let back = move || {
        if let Some(t) = trigger
            .as_ref()
            .and_then(|e| e.dyn_ref::<web_sys::HtmlElement>())
        {
            let _ = t.focus();
        }
    };
    let back2 = back.clone();
    let cancel = move || {
        on_cancel.run(());
        back();
    };
    let cancel2 = cancel.clone();
    let ok = NodeRef::<leptos::html::Button>::new();
    Effect::new(move |_| {
        if let Some(b) = ok.get() {
            let _ = b.focus();
        }
    });
    view! {
        <span
            class="dataset-row__confirm"
            role="alertdialog"
            aria-label="Confirmer l'acceptation"
            on:keydown=move |ev| {
                if ev.key() == "Escape" {
                    ev.stop_propagation();
                    cancel();
                }
            }
        >
            {move || text.get()}
            <button type="button" class="nmx-btn nmx-btn--danger nmx-btn--sm" node_ref=ok
                disabled=move || busy.get()
                on:click=move |_| {
                    on_confirm.run(());
                    back2();
                }>
                "Confirmer"
            </button>
            <button type="button" class="nmx-btn nmx-btn--ghost nmx-btn--sm"
                on:click=move |_| cancel2()>
                "Annuler"
            </button>
        </span>
    }
}

#[component]
pub fn AlertsPage() -> impl IntoView {
    let app = use_app();
    let location = use_location();
    let navigate = use_navigate();
    let ctx = AlertsCtx {
        version: RwSignal::new(0),
        summary: app.alerts,
    };
    provide_context(ctx);

    let status = RwSignal::new(vm::STATUS_FILTERS[0].1);
    let kind = RwSignal::new(None::<AlertKind>);
    let host_text = RwSignal::new(String::new());
    let host = Memo::new(move |_| vm::parse_host_filter(&host_text.get()));
    let limit = RwSignal::new(vm::PAGE);
    let fetch = Memo::new(move |_| fetch_state(&app.state.get()));
    let filters = Memo::new(move |_| vm::Filters {
        status: status.get(),
        kind: kind.get(),
        // An invalid address keeps the last valid filter (the field says why).
        host: host.get().ok().flatten(),
        limit: limit.get(),
    });

    let list = LocalResource::new(move || {
        app.tick.track();
        ctx.version.track();
        let (st, f) = (fetch.get(), filters.get());
        async move {
            // A replay's window does not apply to live-only alerts.
            let (from, to) = vm::page_window(&st, api::now());
            api::get_plain::<AlertPage>(&vm::list_path(&f, from, to)).await
        }
    });
    let page = RwSignal::new(None::<AlertPage>);
    let error = RwSignal::new(None::<String>);
    Effect::new(move |_| match list.get() {
        None => {}
        Some(Ok(p)) => {
            error.set(None);
            if page.with_untracked(|o| o.as_ref() != Some(&p)) {
                page.set(Some(p));
            }
        }
        Some(Err(e)) => error.set(Some(e.message())),
    });
    // Rebuilt only when the page data changes ("il y a …" is updated in
    // place below), so focus and scroll in the table survive a refresh.
    let rows = Memo::new(move |_| page.with(|p| p.as_ref().map(|p| vm::rows(p, api::now()))));
    let selected = RwSignal::new(Vec::<i64>::new());
    let opened = Memo::new(move |_| open_id(&location.pathname.get()));
    let is_open = Memo::new(move |_| opened.get().is_some());

    // Row click -> panel route (keeps the query); the panel's "Fermer" comes back.
    let open = {
        let navigate = navigate.clone();
        move |id: i64| {
            let q = location.search.get_untracked();
            let q = if q.is_empty() || q.starts_with('?') {
                q
            } else {
                format!("?{q}")
            };
            navigate(&format!("/alertes/{id}{q}"), Default::default());
        }
    };
    let to_host = host_click();
    let on_click = move |ev: leptos::ev::MouseEvent| {
        let Some(el) = element(&ev) else { return };
        if has(&el, "input, .tbl__check") {
            return;
        }
        if has(&el, "a[data-ip]") {
            to_host(ev);
            return;
        }
        let id = el
            .closest("tr[data-id]")
            .ok()
            .flatten()
            .and_then(|tr| tr.get_attribute("data-id"))
            .and_then(|s| s.parse().ok());
        if let Some(id) = id {
            open(id);
        }
    };
    let on_change = move |ev: leptos::ev::Event| {
        let Some(el) = element(&ev) else { return };
        let on = js_sys::Reflect::get(&el, &"checked".into())
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if el.has_attribute("data-all") {
            selected.set(if on {
                rows.with_untracked(|r| r.iter().flatten().map(|r| r.id).collect())
            } else {
                Vec::new()
            });
        } else if let Some(id) = el.get_attribute("data-sel").and_then(|s| s.parse().ok()) {
            selected.update(|s| {
                s.retain(|x| *x != id);
                if on {
                    s.push(id);
                }
            });
        }
    };

    let links = link_state();
    let wrap = NodeRef::<leptos::html::Div>::new();
    let html =
        Memo::new(move |_| rows.with(|r| r.as_ref().map(|r| vm::table_html(r, &links.get()))));
    // Checked boxes and the opened row follow the signals without
    // rebuilding the table (focus and scroll stay put).
    Effect::new(move |_| {
        html.track();
        // A refresh drops the ids no longer listed.
        let kept = rows.with(|r| vm::prune(&selected.get_untracked(), r.as_deref().unwrap_or(&[])));
        if kept != selected.get_untracked() {
            selected.set(kept);
        }
        let (Some(el), sel, open) = (wrap.get(), selected.get(), opened.get()) else {
            return;
        };
        let Ok(boxes) = el.query_selector_all("[data-sel]") else {
            return;
        };
        let n = boxes.length();
        for i in 0..n {
            let Some(b) = boxes
                .item(i)
                .and_then(|b| b.dyn_into::<web_sys::Element>().ok())
            else {
                continue;
            };
            let id = b
                .get_attribute("data-sel")
                .and_then(|s| s.parse::<i64>().ok());
            set_prop(&b, "checked", id.is_some_and(|id| sel.contains(&id)));
            if let Some(tr) = b.closest("tr").ok().flatten() {
                let on = id.is_some() && id == open;
                if on {
                    let _ = tr.set_attribute("aria-current", "true");
                } else {
                    let _ = tr.remove_attribute("aria-current");
                }
                if let Ok(Some(pick)) = tr.query_selector("[data-open]") {
                    let _ = pick.set_attribute("aria-pressed", if on { "true" } else { "false" });
                }
            }
        }
        if let Ok(Some(all)) = el.query_selector("[data-all]") {
            let count = sel.len() as u32;
            set_prop(&all, "checked", n > 0 && count == n);
            set_prop(&all, "indeterminate", count > 0 && count < n);
        }
    });

    // "il y a …" of each row, at every tick, without touching the table.
    Effect::new(move |_| {
        app.tick.track();
        html.track();
        let Some(el) = wrap.get() else { return };
        let Ok(list) = el.query_selector_all("[data-ago]") else {
            return;
        };
        let now = api::now();
        for i in 0..list.length() {
            if let Some(e) = list
                .item(i)
                .and_then(|e| e.dyn_into::<web_sys::Element>().ok())
            {
                let t = e
                    .get_attribute("data-ago")
                    .and_then(|s| s.parse::<i64>().ok())
                    .and_then(|s| chrono::DateTime::from_timestamp(s, 0));
                if let Some(t) = t {
                    e.set_text_content(Some(&vm::fmt_ago(now, t)));
                }
            }
        }
    });

    // Bulk triage.
    let confirm = RwSignal::new(false);
    let notice = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    let bulk = move |action: &'static str| {
        let ids = selected.get_untracked();
        if ids.is_empty() || busy.get_untracked() {
            return;
        }
        busy.set(true);
        confirm.set(false);
        leptos::task::spawn_local(async move {
            let body = serde_json::json!({ "ids": ids, "action": action });
            match api::post_json::<_, BulkResult>("/alerts/bulk", Some(&body)).await {
                Ok(r) => {
                    error.set(None);
                    notice.set(Some(vm::bulk_message(&r)));
                    selected.set(Vec::new());
                    ctx.changed();
                }
                Err(e) => error.set(Some(e.message())),
            }
            busy.set(false);
        });
    };

    let summary = move |st: AlertStatus| {
        app.alerts
            .with(|s| {
                s.as_ref()
                    .map(|s| crate::i18n::fmt_count(vm::status_count(s, st)))
            })
            .unwrap_or_else(|| "—".into())
    };
    // Ruling R31: status changed in the last 7 days, from the same summary.
    let week = move |st: AlertStatus| {
        app.alerts
            .with(|s| {
                s.as_ref().map(|s| {
                    let c = &s.changed_7d;
                    crate::i18n::fmt_count(if st == AlertStatus::Traitee {
                        c.traitee
                    } else {
                        c.acceptee
                    })
                })
            })
            .unwrap_or_else(|| "—".into())
    };
    let banner = move || {
        app.alerts
            .with(|s| s.as_ref().and_then(|s| vm::learning_banner(&s.learning)))
            .map(|m| view! { <div class="info-banner" role="status">{m}</div> })
    };

    let status_chips = vm::STATUS_FILTERS
        .into_iter()
        .map(|(label, wire)| {
            let on = move || status.get() == wire;
            view! {
                <button
                    type="button"
                    class="chip"
                    class:chip--on=on
                    aria-pressed=move || on().to_string()
                    on:click=move |_| {
                        limit.set(vm::PAGE);
                        status.set(wire);
                    }
                >
                    {label}
                </button>
            }
        })
        .collect_view();
    let host_error = Signal::derive(move || host.get().err().map(str::to_string));

    let more = move || {
        let (shown, has_more) = page.with(|p| {
            p.as_ref()
                .map(|p| (p.items.len(), p.next_cursor.is_some()))
                .unwrap_or((0, false))
        });
        if !has_more {
            return None;
        }
        Some(if limit.get() < vm::PAGE_MAX {
            view! {
                <div class="alertes__more">
                    <Button
                        size=Size::Sm
                        variant=ButtonVariant::Outline
                        on_click=Callback::new(move |_| {
                            limit.update(|l| *l = (*l + vm::PAGE).min(vm::PAGE_MAX))
                        })
                    >
                        "Afficher plus"
                    </Button>
                    <span class="alertes__note">
                        {format!("{} alertes affichées", crate::i18n::fmt_count(shown as u64))}
                    </span>
                </div>
            }
            .into_any()
        } else {
            view! {
                <p class="alertes__note">
                    "Seules les 500 alertes les plus récentes sont affichées : affinez les filtres ou la période."
                </p>
            }
            .into_any()
        })
    };

    let bulk_bar = move || {
        let n = selected.with(|s| s.len());
        (n > 0).then(|| {
            view! {
                <div class="alertes__bulk" role="group" aria-label="Actions sur la sélection">
                    <span>
                        {format!(
                            "{n} alerte{} sélectionnée{}",
                            if n > 1 { "s" } else { "" },
                            if n > 1 { "s" } else { "" },
                        )}
                    </span>
                    <Button size=Size::Sm variant=ButtonVariant::Secondary disabled=busy
                        on_click=Callback::new(move |_| bulk("vue"))>
                        "Marquer comme vues"
                    </Button>
                    <Button size=Size::Sm variant=ButtonVariant::Secondary disabled=busy
                        on_click=Callback::new(move |_| bulk("traitee"))>
                        "Marquer comme traitées"
                    </Button>
                    <Button size=Size::Sm variant=ButtonVariant::Outline disabled=busy
                        on_click=Callback::new(move |_| confirm.set(true))>
                        "Accepter comme normales"
                    </Button>
                    <Show when=move || confirm.get()>
                        <ConfirmBar
                            text=Signal::derive(move || vm::accept_question(selected.with(|s| s.len())))
                            busy=busy
                            on_confirm=Callback::new(move |_| bulk("accept"))
                            on_cancel=Callback::new(move |_| confirm.set(false))
                        />
                    </Show>
                </div>
            }
        })
    };

    let listed = Memo::new(move |_| rows.with(|r| r.as_ref().map(|r| !r.is_empty())));
    let state_line = move || match listed.get() {
        None => error
            .with(Option::is_none)
            .then(|| view! { <LoadingBar /> }.into_any()),
        Some(false) => Some(
            view! {
                <EmptyState
                    title=vm::EMPTY
                    text="Élargissez la période ou modifiez les filtres."
                />
            }
            .into_any(),
        ),
        Some(true) => None,
    };

    view! {
        <section class="page alertes">
            <div class="graphe__head">
                <h1>"Alertes"</h1>
                <p class="graphe__legend">"Écarts à la ligne de base du trafic direct"</p>
            </div>
            {banner}
            {move || error.get().map(|m| view! { <ErrorBanner message=m /> })}
            <div class="host-kpis">
                {move || {
                    [
                        ("Nouvelles", summary(AlertStatus::Nouvelle)),
                        ("Vues", summary(AlertStatus::Vue)),
                        ("Traitées 7 j", week(AlertStatus::Traitee)),
                        ("Acceptées 7 j", week(AlertStatus::Acceptee)),
                    ]
                        .into_iter()
                        .map(|(label, value)| view! { <MetricStat label=label value=value /> })
                        .collect_view()
                }}
            </div>
            <div class="alertes__layout" class:alertes__layout--open=move || opened.get().is_some()>
                <Card padding="14px">
                    <div class="alertes__filters">
                        <div class="chips" role="group" aria-label="Statut">{status_chips}</div>
                        <label class="nmx-field alertes__kind">
                            <span class="nmx-field__label">"Type"</span>
                            <span class="nmx-field__box">
                                <select
                                    class="nmx-field__input"
                                    inner_html=vm::kind_options_html()
                                    on:change=move |ev| {
                                        limit.set(vm::PAGE);
                                        kind.set(vm::kind_from_wire(&event_target_value(&ev)));
                                    }
                                ></select>
                            </span>
                        </label>
                        <div class="alertes__host">
                            <Input
                                label="Hôte"
                                placeholder="Adresse IP"
                                value=host_text
                                error=host_error
                            />
                        </div>
                    </div>
                    {move || notice.get().map(|m| view! { <p class="alertes__note" role="status">{m}</p> })}
                    {bulk_bar}
                    {state_line}
                    <div
                        class="tbl-wrap tbl-wrap--alerts"
                        hidden=move || listed.get() != Some(true)
                        node_ref=wrap
                        inner_html=move || html.get().unwrap_or_default()
                        on:click=on_click
                        on:change=on_change
                    ></div>
                    {more}
                </Card>
                {move || is_open.get().then(|| view! { <AlertPanel id=opened /> })}
            </div>
        </section>
    }
}

/// The side panel of `/alertes/:id`.
#[component]
fn AlertPanel(#[prop(into)] id: Signal<Option<i64>>) -> impl IntoView {
    let app = use_app();
    let ctx = expect_context::<AlertsCtx>();
    let location = use_location();
    let navigate = use_navigate();

    let res = LocalResource::new(move || {
        app.tick.track();
        ctx.version.track();
        let id = id.get();
        async move {
            match id {
                Some(id) => api::get_plain::<Alert>(&format!("/alerts/{id}"))
                    .await
                    .map(Some),
                None => Ok(None),
            }
        }
    });
    let alert = RwSignal::new(None::<Alert>);
    // Loading error (unknown id…), and the last triage refusal (409 text).
    let error = RwSignal::new(None::<String>);
    let refused = RwSignal::new(None::<String>);
    Effect::new(move |_| match res.get() {
        None => {}
        Some(Ok(a)) => {
            error.set(None);
            if alert.with_untracked(|o| *o != a) {
                alert.set(a);
            }
        }
        Some(Err(e)) => {
            alert.set(None);
            error.set(Some(e.message()));
        }
    });
    // Another alert: drop the last one's errors and answer.
    Effect::new(move |prev: Option<Option<i64>>| {
        let now = id.get();
        if prev.is_some_and(|p| p != now) {
            alert.set(None);
            error.set(None);
            refused.set(None);
        }
        now
    });

    let close = move |_: ()| {
        let q = location.search.get_untracked();
        let q = if q.is_empty() || q.starts_with('?') {
            q
        } else {
            format!("?{q}")
        };
        navigate(&format!("/alertes{q}"), Default::default());
    };

    let busy = RwSignal::new(false);
    // Accepting is final: it asks first (same confirmation as the bulk action).
    let confirm = RwSignal::new(false);
    let act = move |what: &'static str| {
        confirm.set(false);
        let Some(id) = id.get_untracked() else { return };
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        leptos::task::spawn_local(async move {
            let r = if what == "accept" {
                api::post_json::<(), Alert>(&format!("/alerts/{id}/accept"), None).await
            } else {
                api::patch_json::<_, Alert>(
                    &format!("/alerts/{id}"),
                    &serde_json::json!({ "status": what }),
                )
                .await
            };
            match r {
                Ok(a) => {
                    refused.set(None);
                    alert.set(Some(a));
                }
                // 409: the server says why (already handled, final); the
                // refetch below shows the alert as it now is.
                Err(e) => refused.set(Some(e.message())),
            }
            ctx.changed();
            busy.set(false);
        });
    };

    let links = link_state();
    let html =
        Memo::new(move |_| alert.with(|a| a.as_ref().map(|a| vm::panel_html(a, &links.get()))));
    let allowed = Memo::new(move |_| alert.with(|a| a.as_ref().map(|a| vm::actions(a.status))));
    // (label, action, variant) of the buttons the status allows (R25).
    let buttons = move || {
        let Some(ok) = allowed.get() else {
            return Vec::new().into_iter().collect_view();
        };
        [
            (ok.vue, "Marquer comme vue", "vue", ButtonVariant::Secondary),
            (
                ok.traitee,
                "Marquer comme traitée",
                "traitee",
                ButtonVariant::Secondary,
            ),
            (
                ok.accept,
                "Accepter comme normal",
                "accept",
                ButtonVariant::Outline,
            ),
        ]
        .into_iter()
        .filter(|b| b.0)
        .map(|(_, label, what, variant)| {
            view! {
                <Button size=Size::Sm variant=variant disabled=busy
                    on_click=Callback::new(move |_| {
                        if what == "accept" {
                            confirm.set(true);
                        } else {
                            act(what);
                        }
                    })>
                    {label}
                </Button>
            }
        })
        .collect_view()
    };
    let title = move || {
        alert
            .with(|a| {
                a.as_ref()
                    .map(|a| format!("{} · {}", vm::kind_label(a.kind), a.host))
            })
            .unwrap_or_else(|| "Alerte".into())
    };

    // The panel takes focus when it opens or shows another alert.
    let aside = NodeRef::<leptos::html::Aside>::new();
    Effect::new(move |_| {
        id.track();
        confirm.set(false);
        if let Some(a) = aside.get() {
            let _ = a.focus();
        }
    });

    let close_btn = close.clone();
    view! {
        <aside
            class="alert-panel"
            aria-label="Détail de l'alerte"
            tabindex="-1"
            node_ref=aside
            on:keydown=move |ev| {
                if ev.key() == "Escape" {
                    close(());
                }
            }
        >
            <Card padding="16px">
                <div class="alert-panel__head">
                    <h2>{title}</h2>
                    <button type="button" class="chip" on:click=move |_| close_btn(())>"Fermer"</button>
                </div>
                {move || error.get().or(refused.get()).map(|m| view! { <ErrorBanner message=m /> })}
                {move || (html.with(Option::is_none) && error.with(Option::is_none))
                    .then(|| view! { <LoadingBar /> })}
                <div inner_html=move || html.get().unwrap_or_default() on:click=host_click()></div>
                <div class="alert-panel__actions">
                    {buttons}
                <Show when=move || confirm.get()>
                    <ConfirmBar
                        text=Signal::derive(|| vm::accept_question(1))
                        busy=busy
                        on_confirm=Callback::new(move |_| act("accept"))
                        on_cancel=Callback::new(move |_| confirm.set(false))
                    />
                </Show>
                    {move || (allowed.get().is_some_and(|a| !a.vue && !a.traitee && !a.accept)).then(|| view! {
                        <p class="detail__hint">"Alerte acceptée : plus aucune action possible."</p>
                    })}
                </div>
            </Card>
        </aside>
    }
}
