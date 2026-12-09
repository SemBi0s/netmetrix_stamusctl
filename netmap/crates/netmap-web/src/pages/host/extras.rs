//! Names contacted, alerts and files: lists backed by raw events, so each may
//! answer "detail kept N days" instead of rows.

use super::{HostLink, Res, loaded, none_line, raw_line};
use crate::i18n::{fmt_bytes, fmt_count, fmt_time_local};
use crate::pages::host_vm::{self as vm, Listing, Load};
use leptos::prelude::*;
use netmap_types::{AlertSeen, FileSeen, NameSeen};
use nmx_ds::Badge;

#[component]
pub fn NamesCard(
    #[prop(into)] names: Signal<Load<Listing<Vec<NameSeen>>>>,
    retry: Callback<Res>,
) -> impl IntoView {
    view! {
        {move || loaded(names.get(), Res::Names, retry, |l| match l {
            Listing::Raw(d) => raw_line(d),
            Listing::Data(rows) if rows.is_empty() => none_line("Aucun nom contacté."),
            Listing::Data(rows) => view! {
                <div class="tbl-wrap">
                    <table class="tbl">
                        <thead>
                            <tr>
                                <th scope="col">"Nom"</th>
                                <th scope="col">"Source"</th>
                                <th scope="col" class="r">"Fois"</th>
                            </tr>
                        </thead>
                        <tbody>
                            {rows
                                .into_iter()
                                .map(|n| {
                                    let tone = vm::source_tone(&n.source);
                                    view! {
                                        <tr>
                                            <td class="mono">{n.name}</td>
                                            <td><Badge tone=tone>{n.source.to_uppercase()}</Badge></td>
                                            <td class="r mono">{fmt_count(n.count)}</td>
                                        </tr>
                                    }
                                })
                                .collect_view()}
                        </tbody>
                    </table>
                </div>
            }
            .into_any(),
        })}
    }
}

#[component]
pub fn AlertsCard(
    #[prop(into)] alerts: Signal<Load<Listing<Vec<AlertSeen>>>>,
    retry: Callback<Res>,
) -> impl IntoView {
    view! {
        {move || loaded(alerts.get(), Res::Alerts, retry, |l| match l {
            Listing::Raw(d) => raw_line(d),
            Listing::Data(rows) if rows.is_empty() => none_line("Aucune alerte."),
            Listing::Data(rows) => view! {
                <div class="tbl-wrap">
                    <table class="tbl">
                        <thead>
                            <tr>
                                <th scope="col">"Signature"</th>
                                <th scope="col">"Sévérité"</th>
                                <th scope="col" class="r">"Fois"</th>
                                <th scope="col">"Dernière"</th>
                            </tr>
                        </thead>
                        <tbody>
                            {rows.into_iter().map(alert_row).collect_view()}
                        </tbody>
                    </table>
                </div>
            }
            .into_any(),
        })}
    }
}

fn alert_row(a: AlertSeen) -> impl IntoView {
    let (tone, text) = vm::severity(a.severity);
    // TODO(ClearNDR URL): add an "Ouvrir dans ClearNDR" link here once a stable
    // Scirius URL for the signature or the host exists. Until then, no link.
    view! {
        <tr>
            <td>{a.signature}</td>
            <td><Badge tone=tone dot=true>{text}</Badge></td>
            <td class="r mono">{fmt_count(a.count)}</td>
            <td class="mono">{fmt_time_local(a.last)}</td>
        </tr>
    }
}

#[component]
pub fn FilesCard(
    #[prop(into)] files: Signal<Load<Listing<Vec<FileSeen>>>>,
    retry: Callback<Res>,
) -> impl IntoView {
    view! {
        {move || loaded(files.get(), Res::Files, retry, |l| match l {
            Listing::Raw(d) => raw_line(d),
            Listing::Data(rows) if rows.is_empty() => none_line("Aucun fichier transféré."),
            Listing::Data(rows) => view! {
                <div class="tbl-wrap">
                    <table class="tbl">
                        <thead>
                            <tr>
                                <th scope="col">"Fichier"</th>
                                <th scope="col">"Échange"</th>
                                <th scope="col" class="r">"Taille"</th>
                            </tr>
                        </thead>
                        <tbody>
                            {rows
                                .into_iter()
                                .map(|f| {
                                    let (glyph, word) = vm::dir_label(&f.dir);
                                    view! {
                                        <tr>
                                            <td class="mono">{f.filename}</td>
                                            <td>
                                                {f.app_proto.to_uppercase()} " "
                                                <span aria-hidden="true">{glyph}</span>
                                                <span class="sr-only">{word}</span> " "
                                                <HostLink ip=f.peer.clone() />
                                            </td>
                                            <td class="r mono">{fmt_bytes(f.size)}</td>
                                        </tr>
                                    }
                                })
                                .collect_view()}
                        </tbody>
                    </table>
                </div>
            }
            .into_any(),
        })}
    }
}
