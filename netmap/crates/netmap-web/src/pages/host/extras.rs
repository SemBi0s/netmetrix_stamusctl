//! Names contacted, alerts and files: lists backed by raw events, so each may
//! answer "detail kept N days" instead of rows.

use super::{Raw, Res, list_card, table};
use crate::i18n::{fmt_bytes, fmt_count, fmt_time_local};
use crate::pages::host_vm::{self as vm, Cell};
use leptos::prelude::*;
use netmap_types::{AlertSeen, FileSeen, NameSeen};

const NAME_COLS: &[(&str, bool)] = &[("Nom", false), ("Source", false), ("Fois", true)];
const ALERT_COLS: &[(&str, bool)] = &[
    ("Signature", false),
    ("Sévérité", false),
    ("Fois", true),
    ("Dernière", false),
];
const FILE_COLS: &[(&str, bool)] = &[("Fichier", false), ("Échange", false), ("Taille", true)];

pub fn names_card(names: Signal<Raw>, retry: Callback<Res>) -> impl IntoView {
    move || {
        list_card::<Vec<NameSeen>>(names.get(), Res::Names, retry, |rows| {
            let rows = rows
                .into_iter()
                .map(|n| {
                    vec![
                        Cell::Mono(n.name),
                        Cell::Badge(vm::source_tone(&n.source), n.source.to_uppercase(), false),
                        Cell::Num(fmt_count(n.count)),
                    ]
                })
                .collect();
            table(NAME_COLS, rows, "Aucun nom contacté.")
        })
    }
}

// TODO(ClearNDR URL): add an "Ouvrir dans ClearNDR" link to the alert rows once a
// stable Scirius URL for the signature or the host exists. Until then, no link.
pub fn alerts_card(alerts: Signal<Raw>, retry: Callback<Res>) -> impl IntoView {
    move || {
        list_card::<Vec<AlertSeen>>(alerts.get(), Res::Alerts, retry, |rows| {
            let rows = rows
                .into_iter()
                .map(|a| {
                    let (tone, text) = vm::severity(a.severity);
                    vec![
                        Cell::Text(a.signature),
                        Cell::Badge(tone, text, true),
                        Cell::Num(fmt_count(a.count)),
                        Cell::Mono(fmt_time_local(a.last)),
                    ]
                })
                .collect();
            table(ALERT_COLS, rows, "Aucune alerte.")
        })
    }
}

pub fn files_card(files: Signal<Raw>, retry: Callback<Res>) -> impl IntoView {
    move || {
        list_card::<Vec<FileSeen>>(files.get(), Res::Files, retry, |rows| {
            let rows = rows
                .into_iter()
                .map(|f| {
                    vec![
                        Cell::Mono(f.filename),
                        Cell::Exchange(f.app_proto.to_uppercase(), vm::dir_label(&f.dir), f.peer),
                        Cell::Num(fmt_bytes(f.size)),
                    ]
                })
                .collect();
            table(FILE_COLS, rows, "Aucun fichier transféré.")
        })
    }
}
