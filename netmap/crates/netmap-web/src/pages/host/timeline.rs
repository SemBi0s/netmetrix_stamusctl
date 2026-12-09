//! "Trafic dans le temps": SVG bars, sent up (ink) and received down (green).
//! Pointer hover and the arrow keys both drive the same tooltip.

use super::{Res, loaded, none_line, phase_of};
use crate::i18n::fmt_time_local;
use crate::pages::graphe::Phase;
use crate::pages::host_vm::{self as vm, Load};
use leptos::prelude::*;
use netmap_types::TimelineResponse;

#[component]
pub fn TimelineCard(
    #[prop(into)] timeline: Signal<Load<TimelineResponse>>,
    retry: Callback<Res>,
) -> impl IntoView {
    let phase = Memo::new(move |_| phase_of(&timeline.get(), |t| t.points.is_empty()));
    view! {
        {move || match phase.get() {
            Phase::Ready => view! { <Chart timeline=timeline /> }.into_any(),
            Phase::Empty => none_line("Aucun trafic sur cette période."),
            _ => loaded(timeline.get_untracked(), Res::Timeline, retry, |_| ().into_any()),
        }}
    }
}

#[component]
fn Chart(timeline: Signal<Load<TimelineResponse>>) -> impl IntoView {
    let tl = Memo::new(move |_| match timeline.get() {
        Load::Ready(t) => t,
        _ => TimelineResponse {
            step_secs: 60,
            points: vec![],
        },
    });
    let geom = Memo::new(move |_| tl.with(|t| vm::timeline_geom(&t.points, t.step_secs)));
    let active = RwSignal::new(None::<usize>);
    // The tip is announced only when the keyboard moves it, not on pointer hover.
    let kbd = RwSignal::new(false);
    let len = move || tl.with(|t| t.points.len());
    let tip = move || {
        active
            .get()
            .and_then(|i| tl.with(|t| t.points.get(i).map(vm::tip_text)))
    };
    let tip_left = move || {
        let i = active.get()?;
        let c = geom.with(|g| {
            g.bars
                .get(i)
                .map(|b| (b.sx + b.sw / 2.0) / vm::TL_W * 100.0)
        })?;
        Some(format!("left:{:.1}%", c.clamp(8.0, 92.0)))
    };
    let edge = move |last: bool| {
        tl.with(|t| {
            let p = if last {
                t.points.last()
            } else {
                t.points.first()
            };
            p.map(|p| fmt_time_local(p.t)).unwrap_or_default()
        })
    };
    let slots = move || {
        let g = geom.get();
        let mid = g.mid;
        g.bars
            .into_iter()
            .enumerate()
            .map(|(i, b)| {
                let on = move || active.get() == Some(i);
                view! {
                    <g
                        on:mouseenter=move |_| {
                            kbd.set(false);
                            active.set(Some(i));
                        }
                        on:mouseleave=move |_| active.set(None)
                    >
                        <rect class="tl__slot" class:tl__slot--on=on x=b.sx y="0" width=b.sw height=vm::TL_H />
                        <rect class="tl__up" x=b.x y=mid - b.up width=b.w height=b.up />
                        <rect class="tl__down" x=b.x y=mid width=b.w height=b.down />
                    </g>
                }
            })
            .collect_view()
    };
    view! {
        <div
            class="tl"
            tabindex="0"
            role="group"
            aria-label="Trafic dans le temps. Flèches gauche et droite pour parcourir les intervalles, Début et Fin pour les extrémités, Échap pour quitter."
            on:keydown=move |ev| {
                let k = ev.key();
                if matches!(k.as_str(), "ArrowLeft" | "ArrowRight" | "Home" | "End") {
                    ev.prevent_default();
                }
                kbd.set(true);
                let cur = active.get_untracked();
                let next = vm::step_index(cur, &k, len());
                if next != cur {
                    active.set(next);
                }
            }
            on:blur=move |_| active.set(None)
        >
            <svg
                class="tl__svg"
                viewBox=format!("0 0 {} {}", vm::TL_W, vm::TL_H)
                preserveAspectRatio="none"
                aria-hidden="true"
            >
                <line class="tl__axis" x1="0" x2=vm::TL_W y1=vm::TL_H / 2.0 y2=vm::TL_H / 2.0 />
                {slots}
            </svg>
            <div class="tl__tip" style=tip_left role="status" aria-live=move || if kbd.get() { "polite" } else { "off" }>
                {tip}
            </div>
            <div class="tl__labels">
                <span class="mono">{move || edge(false)}</span>
                <span class="tl__legend">
                    <i class="tl__key tl__key--up"></i>
                    "Envoyé ↑ "
                    <i class="tl__key tl__key--down"></i>
                    "Reçu ↓"
                </span>
                <span class="mono">{move || edge(true)}</span>
            </div>
        </div>
    }
}
