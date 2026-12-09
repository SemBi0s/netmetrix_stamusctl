use leptos::prelude::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Ok,
    Warn,
    Crit,
    Info,
    Idle,
}

impl Status {
    fn class(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Crit => "crit",
            Self::Info => "info",
            Self::Idle => "idle",
        }
    }
}

#[component]
pub fn StatusDot(
    #[prop(optional)] status: Status,
    #[prop(optional, into)] label: Option<String>,
    #[prop(optional)] pulse: bool,
    #[prop(default = 9)] size: u32,
) -> impl IntoView {
    view! {
        <span class=format!("nmx-status nmx-status--{}", status.class())>
            <span class="nmx-status__dot" style=format!("width:{size}px;height:{size}px")>
                {pulse.then(|| view! { <span class="nmx-status__ping"></span> })}
                <span class="nmx-status__core"></span>
            </span>
            {label.map(|l| view! { <span class="nmx-status__label">{l}</span> })}
        </span>
    }
}
