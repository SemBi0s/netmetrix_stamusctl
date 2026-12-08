use leptos::prelude::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Trend {
    Up,
    Down,
    #[default]
    Flat,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GoodWhen {
    #[default]
    Up,
    Down,
}

#[component]
pub fn MetricStat(
    #[prop(into)] label: String,
    #[prop(into)] value: String,
    #[prop(optional, into)] unit: Option<String>,
    #[prop(optional, into)] delta: Option<String>,
    #[prop(optional)] trend: Trend,
    #[prop(optional)] good_when: GoodWhen,
    #[prop(optional)] icon: Option<AnyView>,
) -> impl IntoView {
    let tone = match (trend, good_when) {
        (Trend::Flat, _) => "flat",
        (Trend::Up, GoodWhen::Up) | (Trend::Down, GoodWhen::Down) => "ok",
        _ => "crit",
    };
    let arrow = match trend {
        Trend::Up => "▲",
        Trend::Down => "▼",
        Trend::Flat => "—",
    };
    view! {
        <div class="nmx-metric">
            <div class="nmx-metric__head">
                {icon.map(|i| view! { <span class="nmx-metric__icon">{i}</span> })}
                <span class="nmx-metric__label">{label}</span>
            </div>
            <div class="nmx-metric__body">
                <span class="nmx-mono nmx-metric__value">{value}</span>
                {unit.map(|u| view! { <span class="nmx-mono nmx-metric__unit">{u}</span> })}
            </div>
            {delta.map(|d| view! {
                <span class=format!("nmx-mono nmx-metric__delta nmx-metric__delta--{tone}")>
                    <span class="nmx-metric__arrow">{arrow}</span>
                    {d}
                </span>
            })}
        </div>
    }
}
