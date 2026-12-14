use leptos::prelude::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Elevation {
    Flat,
    #[default]
    Sm,
    Md,
    Lg,
}

impl Elevation {
    fn class(self) -> &'static str {
        match self {
            Self::Flat => "flat",
            Self::Sm => "sm",
            Self::Md => "md",
            Self::Lg => "lg",
        }
    }
}

#[component]
pub fn Card(
    #[prop(optional)] elevation: Elevation,
    /// Any CSS padding value; defaults to `var(--space-6)` via the stylesheet.
    #[prop(optional, into)]
    padding: Option<String>,
    #[prop(optional)] accent: bool,
    #[prop(optional)] interactive: bool,
    children: Children,
) -> impl IntoView {
    let mut class = format!("nmx-card nmx-card--{}", elevation.class());
    if accent {
        class.push_str(" nmx-card--accent");
    }
    if interactive {
        class.push_str(" nmx-card--interactive");
    }
    let style = padding.map(|p| format!("padding:{p}"));
    view! {
        <div class=class style=style>
            {accent.then(|| view! { <span class="nmx-card__accent"></span> })}
            {children()}
        </div>
    }
}
