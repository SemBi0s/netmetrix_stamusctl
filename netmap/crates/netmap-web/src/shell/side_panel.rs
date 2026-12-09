//! Right-hand panel shared by the dashboards: ranked top talkers, then a
//! "Détail" area for the hovered or selected item.

use crate::canvas::model::rank_step;
use crate::pages::graphe_vm::talker_bytes;
use leptos::prelude::*;
use netmap_types::TopTalker;
use nmx_ds::{Badge, Card, Tone};
use std::collections::HashSet;

/// CSS colour of a green-ramp step (`nmx-green-700` … `400`).
pub fn ramp_var(step: u8) -> &'static str {
    match step {
        0 => "var(--nmx-green-700)",
        1 => "var(--nmx-green-600)",
        2 => "var(--nmx-green-500)",
        _ => "var(--nmx-green-400)",
    }
}

/// - `top`: ranked rows; each is a link to the host page (`href`), focusable,
///   so it is the keyboard path into the graph.
/// - `eyebrow`: title above the rows (`Top talkers · 1 h`).
/// - `detail`: content of the "Détail" area (render a hint when empty).
/// - `alerted`: hosts to flag with the word "Alerte".
/// - `selected`: id highlighted in the list.
/// - `on_focus`: `Some(ip)` when a row gets keyboard focus, `None` on blur.
/// - `on_hover`: same for the pointer.
#[component]
pub fn SidePanel(
    #[prop(into)] top: Signal<Vec<TopTalker>>,
    #[prop(into)] eyebrow: Signal<String>,
    #[prop(into)] detail: ViewFn,
    #[prop(into)] href: Callback<String, String>,
    #[prop(into)] on_open: Callback<String>,
    #[prop(optional, into)] alerted: Option<Signal<HashSet<String>>>,
    #[prop(optional, into)] selected: Option<Signal<Option<String>>>,
    #[prop(optional, into)] on_focus: Option<Callback<Option<String>>>,
    #[prop(optional, into)] on_hover: Option<Callback<Option<String>>>,
) -> impl IntoView {
    let focus = move |ip: Option<String>| {
        if let Some(cb) = on_focus {
            cb.run(ip);
        }
    };
    let hover = move |ip: Option<String>| {
        if let Some(cb) = on_hover {
            cb.run(ip);
        }
    };
    view! {
        <aside class="side-panel" aria-label="Panneau latéral">
            <Card padding="16px">
                <p class="eyebrow">{move || eyebrow.get()}</p>
                <ol class="talkers">
                    {move || {
                        let rows = top.get();
                        if rows.is_empty() {
                            return view! { <li class="talkers__empty">"Aucun hôte sur cette période."</li> }
                                .into_any();
                        }
                        rows.into_iter()
                            .map(|t| {
                                let ip = t.ip.clone();
                                let (ip_in, ip_out, ip_click) = (ip.clone(), ip.clone(), ip.clone());
                                let (ip_sel, ip_alert) = (ip.clone(), ip.clone());
                                let link = href.run(ip.clone());
                                let step = rank_step(Some(t.rank));
                                let volume = talker_bytes(&t);
                                let is_sel = Signal::derive(move || {
                                    selected
                                        .map(|s| s.get().as_deref() == Some(ip_sel.as_str()))
                                        .unwrap_or(false)
                                });
                                let is_alert = Signal::derive(move || {
                                    alerted.map(|a| a.with(|a| a.contains(&ip_alert))).unwrap_or(false)
                                });
                                view! {
                                    <li>
                                        <a
                                            class="talker"
                                            class:talker--sel=move || is_sel.get()
                                            href=format!("{}{}", crate::shell::BASE_PATH, link)
                                            aria-current=move || is_sel.get().then_some("true")
                                            on:click=move |ev| {
                                                if !(ev.ctrl_key() || ev.meta_key() || ev.shift_key() || ev.button() != 0) {
                                                    ev.prevent_default();
                                                    on_open.run(ip_click.clone());
                                                }
                                            }
                                            on:mouseenter=move |_| hover(Some(ip_in.clone()))
                                            on:mouseleave=move |_| hover(None)
                                            on:focus=move |_| focus(Some(ip_out.clone()))
                                            on:blur=move |_| focus(None)
                                        >
                                            <span class="talker__rank">
                                                <span
                                                    class="talker__dot"
                                                    style=step.map(|s| format!("background:{}", ramp_var(s)))
                                                    aria-hidden="true"
                                                ></span>
                                                <Badge tone=Tone::Ok>{format!("#{}", t.rank)}</Badge>
                                            </span>
                                            <span class="talker__label">{t.label}</span>
                                            <Show when=move || is_alert.get()>
                                                <span class="talker__alert">
                                                    <Badge tone=Tone::Crit dot=true>"Alerte"</Badge>
                                                </span>
                                            </Show>
                                            <span class="talker__bytes mono">{volume}</span>
                                        </a>
                                    </li>
                                }
                            })
                            .collect_view()
                            .into_any()
                    }}
                </ol>
                <p class="eyebrow eyebrow--detail">"Détail"</p>
                <div class="detail" aria-live="polite">{move || detail.run()}</div>
            </Card>
        </aside>
    }
}
