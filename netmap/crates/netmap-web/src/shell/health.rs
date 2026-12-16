//! Top-bar ingestion chip, from `/health`, polled every 30 s whatever the
//! view (a fixed range never refreshes the pages).

use super::REFRESH_MS;
use crate::api::{self, ApiError};
use crate::i18n::fmt_count;
use leptos::prelude::*;
use serde::Deserialize;

/// The fields of `netmap_types::Health` the chip reads (the bundle budget
/// keeps the decoder small; the names are checked against the shared type
/// by the `lite_matches_the_shared_type` test).
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Health {
    pub eve_present: bool,
    pub ingest_lag_secs: Option<f64>,
    #[serde(default)]
    pub caught_up: bool,
    /// `NETMAP_COLD_AFTER_DAYS`, 0 when packing is off.
    #[serde(default)]
    pub cold_after_days: u32,
}

/// The cold threshold of a health answer; `0` (no packing) is `None`.
pub fn cold_threshold(h: &Health) -> Option<u32> {
    (h.cold_after_days > 0).then_some(h.cold_after_days)
}

/// Lag (s) above which the chip says the collector is behind.
pub const BEHIND_SECS: f64 = 10.0;

#[derive(Clone, Debug, PartialEq)]
pub enum Ingest {
    UpToDate,
    /// Behind by this many whole seconds.
    Behind(u64),
    NoEve,
    /// Reading a back-log with no live event yet (first back-fill, a
    /// replay import): the lag is unknown.
    CatchingUp,
}

pub fn ingest_status(h: &Health) -> Ingest {
    if !h.eve_present {
        return Ingest::NoEve;
    }
    match h.ingest_lag_secs {
        Some(l) if l > BEHIND_SECS => Ingest::Behind(l.round() as u64),
        None if !h.caught_up => Ingest::CatchingUp,
        _ => Ingest::UpToDate,
    }
}

/// Fetches `/health`, then calls `then`; one future type for the chip and
/// the CSV check (the bundle budget).
pub fn fetch_health(then: Box<dyn FnOnce(Result<Health, ApiError>)>) {
    leptos::task::spawn_local(async move { then(api::get_plain("/health").await) });
}

/// Whether the session is still valid, from a [`fetch_health`] answer:
/// `false` once it is lost (the browser is then sent to the login page).
pub fn session_alive(r: &Result<Health, ApiError>) -> bool {
    !matches!(r, Err(ApiError::Unauthenticated))
}

#[component]
pub fn HealthChip() -> impl IntoView {
    let health = RwSignal::new(None::<Health>);
    let app = super::use_app();
    let (alerts, cold_after_days) = (app.alerts, app.cold_after_days);
    // The alert summary (nav badge) rides on the same 30 s timer.
    let poll = move || {
        fetch_health(Box::new(move |r| {
            // A failed poll keeps the last threshold.
            if let Ok(h) = &r {
                cold_after_days.set(cold_threshold(h));
            }
            health.set(r.ok());
        }));
        super::topbar::refresh_alerts(alerts);
    };
    poll();
    // The top bar is never unmounted: the timer lives as long as the page.
    gloo_timers::callback::Interval::new(REFRESH_MS, poll).forget();
    move || {
        health.get().map(|h| {
            let (class, text, n) = match ingest_status(&h) {
                Ingest::UpToDate => ("nmx-status nmx-status--ok", "À jour", None),
                Ingest::Behind(s) => (
                    "nmx-status nmx-status--warn",
                    "Retard d'ingestion : ",
                    Some(fmt_count(s)),
                ),
                Ingest::NoEve => ("nmx-status nmx-status--crit", "Aucun eve.json trouvé", None),
                Ingest::CatchingUp => ("nmx-status nmx-status--idle", "Rattrapage en cours…", None),
            };
            // nmx-ds StatusDot markup, without its formatted size.
            view! {
                <span class="health-chip" role="status">
                    <span class=class>
                        <span class="nmx-status__dot health-chip__dot">
                            <span class="nmx-status__core"></span>
                        </span>
                    </span>
                    {text}
                    {n.map(|n| view! { <span class="mono">{n}</span>" s" })}
                </span>
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `caught_up` as the server sets it: a lag of 0 means caught up.
    fn health(eve: bool, lag: Option<f64>) -> Health {
        Health {
            eve_present: eve,
            ingest_lag_secs: lag,
            caught_up: lag == Some(0.0),
            cold_after_days: 0,
        }
    }

    #[test]
    fn lite_matches_the_shared_type() {
        let full = netmap_types::Health {
            eve_present: true,
            ingest_lag_secs: Some(0.0),
            last_event_age_secs: Some(7.5),
            caught_up: true,
            events_per_sec: 3.0,
            skipped_lines: 1,
            db_bytes: 2,
            parquet_bytes: 3,
            cold_bytes: 5,
            thaw_bytes: 6,
            cold_after_days: 7,
            rss_bytes: 4,
            skip_example: None,
        };
        let lite: Health = serde_json::from_value(serde_json::to_value(full).unwrap()).unwrap();
        let expected = Health {
            cold_after_days: 7,
            ..health(true, Some(0.0))
        };
        assert_eq!(lite, expected);
        assert_eq!(cold_threshold(&lite), Some(7));
        assert_eq!(cold_threshold(&health(true, None)), None, "0 means off");
    }

    #[test]
    fn chip_states() {
        assert_eq!(ingest_status(&health(true, Some(0.0))), Ingest::UpToDate);
        // Caught up, no live event ever (replay-only file): nothing waits.
        let idle = Health {
            caught_up: true,
            ..health(true, None)
        };
        assert_eq!(ingest_status(&idle), Ingest::UpToDate);
        // Reading a back-log with no live event yet: the lag is unknown.
        assert_eq!(ingest_status(&health(true, None)), Ingest::CatchingUp);
        // A few seconds behind is normal under load: not shown.
        assert_eq!(ingest_status(&health(true, Some(9.6))), Ingest::UpToDate);
        assert_eq!(ingest_status(&health(true, Some(42.4))), Ingest::Behind(42));
        assert_eq!(ingest_status(&health(false, Some(3.0))), Ingest::NoEve);
        assert!(!session_alive(&Err(ApiError::Unauthenticated)));
        assert!(session_alive(&Err(ApiError::Message("x".into()))));
        assert!(session_alive(&Ok(Health::default())));
    }
}
