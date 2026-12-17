use super::AppCtx;
use chrono::{DateTime, Duration, Utc};
use leptos::prelude::*;

#[component]
pub fn EmptyState(
    #[prop(optional, into)] title: Option<String>,
    #[prop(optional, into)] text: Option<String>,
) -> impl IntoView {
    let title = title.unwrap_or_else(|| "Aucune donnée sur cette période".into());
    let text =
        text.unwrap_or_else(|| "Vérifiez la période ou le jeu de données sélectionné.".into());
    view! {
        <div class="empty-state" role="status">
            <p class="empty-state__title">{title}</p>
            <p class="empty-state__text">{text}</p>
        </div>
    }
}

/// Whether a view of `dataset` starting at `range_start` reads days the
/// server has packed, so its first answer may wait on their decompression.
/// The server packs by UTC date: the days before `today - cold_after_days`
/// (today being `now`'s UTC date). Only the live dataset is packed; `None`:
/// packing is off.
pub fn reaches_cold(
    dataset: &str,
    range_start: DateTime<Utc>,
    now: DateTime<Utc>,
    cold_after_days: Option<u32>,
) -> bool {
    dataset == crate::state::LIVE
        && cold_after_days.is_some_and(|d| {
            range_start.date_naive() < now.date_naive() - Duration::days(i64::from(d))
        })
}

#[component]
pub fn LoadingBar(
    /// For loads that make no range query (Paramètres): never show the
    /// unpacking note.
    #[prop(optional)]
    no_cold_note: bool,
) -> impl IntoView {
    // Outside the shell (no context) there is no range to look at.
    let ctx = use_context::<AppCtx>();
    let unpacking = move || {
        ctx.filter(|_| !no_cold_note).is_some_and(|c| {
            let now = crate::api::now();
            let (dataset, start) = c.state.with(|st| (st.dataset.clone(), st.window(now).0));
            reaches_cold(&dataset, start, now, c.cold_after_days.get())
        })
    };
    view! {
        <div class="loading-bar" role="progressbar" aria-label="Chargement en cours">
            <span class="loading-bar__fill"></span>
        </div>
        {move || {
            unpacking().then(|| view! { <p class="loading-note" role="status">"Décompression des jours archivés…"</p> })
        }}
    }
}

#[component]
pub fn ErrorBanner(#[prop(into)] message: String) -> impl IntoView {
    view! {
        <div class="error-banner" role="alert">
            <strong>"Erreur : "</strong>
            {message}
        </div>
    }
}

#[component]
pub fn NotFound() -> impl IntoView {
    view! {
        <EmptyState
            title="Page introuvable"
            text="Utilisez les onglets pour revenir à la carte."
        />
    }
}

/// Inline confirmation (`alertdialog`): focus goes to "Confirmer" when it
/// opens, Escape or "Annuler" cancels, and focus returns to the control that
/// opened it. When that control is gone after the action (a bar that
/// closes, a button the new state hides), the page calls [`refocus_if_lost`].
#[component]
pub fn ConfirmBar(
    /// Accessible name of the dialog.
    #[prop(into)]
    label: String,
    #[prop(into)] text: Signal<String>,
    #[prop(into)] busy: Signal<bool>,
    on_confirm: Callback<()>,
    on_cancel: Callback<()>,
) -> impl IntoView {
    let trigger = send_wrapper::SendWrapper::new(document().active_element());
    let back = move || {
        if let Some(t) = trigger
            .as_ref()
            .and_then(|e| wasm_bindgen::JsCast::dyn_ref::<web_sys::HtmlElement>(e))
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
            aria-label=label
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

/// On the next frame (after the DOM update), when focus was lost (on
/// `<body>`, or on an element that left the page), moves it to the element
/// `fallback` finds.
pub fn refocus_if_lost(fallback: impl FnOnce() -> Option<web_sys::HtmlElement> + 'static) {
    request_animation_frame(move || {
        let lost = document()
            .active_element()
            .is_none_or(|e| !e.is_connected() || e.tag_name() == "BODY");
        if lost && let Some(el) = fallback() {
            let _ = el.focus();
        }
    });
}

/// The first element matching `sel`, as a focusable element.
pub fn find_html(sel: &str) -> Option<web_sys::HtmlElement> {
    let el = document().query_selector(sel).ok().flatten()?;
    wasm_bindgen::JsCast::dyn_into::<web_sys::HtmlElement>(el).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::LIVE;
    use chrono::TimeZone;

    #[test]
    fn reaches_cold_when_the_range_starts_before_the_threshold() {
        let now = Utc.with_ymd_and_hms(2026, 12, 16, 12, 0, 0).unwrap();
        assert!(reaches_cold(LIVE, now - Duration::days(8), now, Some(7)));
        assert!(!reaches_cold(LIVE, now - Duration::days(6), now, Some(7)));
        assert!(!reaches_cold(LIVE, now - Duration::days(30), now, None));
        // Replays are never packed.
        assert!(!reaches_cold(
            "replay-1",
            now - Duration::days(30),
            now,
            Some(7)
        ));
        // By UTC date, as the server packs: 2026-12-09 (today - 7) is still
        // warm all day long, 2026-12-08 is cold from its first second to
        // its last.
        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        assert!(!reaches_cold(LIVE, now - Duration::days(7), now, Some(7)));
        assert!(!reaches_cold(
            LIVE,
            now - Duration::days(7) - Duration::seconds(1),
            now,
            Some(7)
        ));
        assert!(!reaches_cold(
            LIVE,
            at("2026-12-09T00:00:00Z"),
            now,
            Some(7)
        ));
        assert!(reaches_cold(LIVE, at("2026-12-08T23:59:59Z"), now, Some(7)));
        assert!(reaches_cold(LIVE, at("2026-12-08T00:00:00Z"), now, Some(7)));
        // Just after midnight UTC, yesterday's boundary moved by a day.
        let early = at("2026-12-17T00:00:01Z");
        assert!(reaches_cold(
            LIVE,
            at("2026-12-09T23:00:00Z"),
            early,
            Some(7)
        ));
    }
}
