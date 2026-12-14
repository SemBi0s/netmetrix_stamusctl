use leptos::ev::MouseEvent;
use leptos::prelude::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ButtonVariant {
    #[default]
    Primary,
    Secondary,
    Outline,
    Ghost,
    Danger,
}

impl ButtonVariant {
    fn class(self) -> &'static str {
        match self {
            Self::Primary => "nmx-btn--primary",
            Self::Secondary => "nmx-btn--secondary",
            Self::Outline => "nmx-btn--outline",
            Self::Ghost => "nmx-btn--ghost",
            Self::Danger => "nmx-btn--danger",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Size {
    Sm,
    #[default]
    Md,
    Lg,
}

impl Size {
    pub(crate) fn class(self) -> &'static str {
        match self {
            Self::Sm => "sm",
            Self::Md => "md",
            Self::Lg => "lg",
        }
    }
}

#[component]
pub fn Button(
    #[prop(optional)] variant: ButtonVariant,
    #[prop(optional)] size: Size,
    #[prop(optional)] full_width: bool,
    #[prop(into, optional)] disabled: Signal<bool>,
    #[prop(optional)] on_click: Option<Callback<MouseEvent>>,
    #[prop(optional)] icon_left: Option<AnyView>,
    #[prop(optional)] icon_right: Option<AnyView>,
    children: Children,
) -> impl IntoView {
    let class = format!(
        "nmx-btn {} nmx-btn--{}{}",
        variant.class(),
        size.class(),
        if full_width { " nmx-btn--full" } else { "" }
    );
    view! {
        <button
            type="button"
            class=class
            disabled=move || disabled.get()
            on:click=move |ev| {
                if let Some(cb) = on_click {
                    cb.run(ev);
                }
            }
        >
            {icon_left}
            {children()}
            {icon_right}
        </button>
    }
}
