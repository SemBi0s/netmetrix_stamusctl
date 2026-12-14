//! Header (IP, badges, names, MAC, first/last seen) and the four KPIs.

use super::{Res, loaded};
use crate::i18n::{fmt_bytes, fmt_count, fmt_time_local};
use crate::pages::host_vm::{Load, fmt_delta};
use leptos::prelude::*;
use netmap_types::HostSummary;
use nmx_ds::{Badge, Card, MetricStat, Tone};

#[component]
pub fn HostHeader(ip: String, #[prop(into)] summary: Signal<Load<HostSummary>>) -> impl IntoView {
    view! {
        <header class="host-head">
            <div class="host-head__main">
                <h1 class="host-head__ip mono">{ip}</h1>
                {move || match summary.get() {
                    Load::Ready(h) => badges(&h),
                    _ => ().into_any(),
                }}
            </div>
            {move || match summary.get() {
                Load::Ready(h) => details(&h),
                _ => ().into_any(),
            }}
        </header>
    }
}

fn badges(h: &HostSummary) -> AnyView {
    let (internal, network, rank) = (h.internal, h.network.clone(), h.rank);
    view! {
        <span class="host-head__badges">
            <Badge>{if internal { "Interne" } else { "Externe" }}</Badge>
            {network.map(|n| view! { <Badge tone=Tone::Accent>{n}</Badge> })}
            {rank.map(|r| view! { <Badge tone=Tone::Ok>{format!("Top talker n°{r}")}</Badge> })}
        </span>
    }
    .into_any()
}

fn details(h: &HostSummary) -> AnyView {
    let names = (!h.names.is_empty()).then(|| format!("Noms : {}", h.names.join(", ")));
    let mac = h.mac.as_ref().map(|m| match &h.mac_vendor {
        Some(v) => format!("MAC {m} ({v})"),
        None => format!("MAC {m}"),
    });
    view! {
        <div class="host-head__meta">
            <p class="host-head__line">
                {names} {mac.map(|m| view! { <span class="mono">{m}</span> })}
            </p>
            <p class="host-head__seen">
                {format!(
                    "Première vue {} · Dernière vue {}",
                    fmt_time_local(h.first_seen),
                    fmt_time_local(h.last_seen),
                )}
            </p>
        </div>
    }
    .into_any()
}

#[component]
pub fn Kpis(
    #[prop(into)] summary: Signal<Load<HostSummary>>,
    retry: Callback<Res>,
) -> impl IntoView {
    view! {
        <div class="host-kpis">
            {move || loaded(summary.get(), Res::Summary, retry, |h| kpi_cards(&h))}
        </div>
    }
}

/// `Envoyé` / `Reçu`: the delta is optional (no previous period to compare).
fn delta_stat(label: &'static str, bytes: u64, pct: Option<f64>) -> AnyView {
    let value = fmt_bytes(bytes);
    match fmt_delta(pct) {
        Some((trend, text)) => view! {
            <MetricStat label=label value=value delta=text trend=trend />
        }
        .into_any(),
        None => view! { <MetricStat label=label value=value /> }.into_any(),
    }
}

fn kpi_cards(h: &HostSummary) -> AnyView {
    let flows = fmt_count(h.flows_out.saturating_add(h.flows_in));
    let flows_unit = format!(
        "sortants {} · entrants {}",
        fmt_count(h.flows_out),
        fmt_count(h.flows_in)
    );
    let peers = fmt_count(h.peers_internal.saturating_add(h.peers_external));
    let peers_unit = format!(
        "internes {} · externes {}",
        fmt_count(h.peers_internal),
        fmt_count(h.peers_external)
    );
    let sent = delta_stat("Envoyé", h.bytes_out, h.delta_out_pct);
    let received = delta_stat("Reçu", h.bytes_in, h.delta_in_pct);
    view! {
        <Card padding="14px">{sent}</Card>
        <Card padding="14px">{received}</Card>
        <Card padding="14px">
            <MetricStat label="Flux" value=flows unit=flows_unit />
        </Card>
        <Card padding="14px">
            <MetricStat label="Pairs" value=peers unit=peers_unit />
        </Card>
    }
    .into_any()
}
