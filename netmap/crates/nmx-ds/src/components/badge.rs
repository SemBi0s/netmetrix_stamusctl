use leptos::prelude::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tone {
    #[default]
    Neutral,
    Accent,
    Ok,
    Warn,
    Crit,
    Info,
}

impl Tone {
    pub(crate) fn class(self) -> &'static str {
        match self {
            Self::Neutral => "neutral",
            Self::Accent => "accent",
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Crit => "crit",
            Self::Info => "info",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BadgeVariant {
    #[default]
    Soft,
    Solid,
    Outline,
}

impl BadgeVariant {
    fn class(self) -> &'static str {
        match self {
            Self::Soft => "soft",
            Self::Solid => "solid",
            Self::Outline => "outline",
        }
    }
}

#[component]
pub fn Badge(
    #[prop(optional)] tone: Tone,
    #[prop(optional)] variant: BadgeVariant,
    #[prop(optional)] dot: bool,
    children: Children,
) -> impl IntoView {
    let class = format!(
        "nmx-badge nmx-badge--{} nmx-badge--{}",
        tone.class(),
        variant.class()
    );
    view! {
        <span class=class>
            {dot.then(|| view! { <span class="nmx-badge__dot"></span> })}
            {children()}
        </span>
    }
}
