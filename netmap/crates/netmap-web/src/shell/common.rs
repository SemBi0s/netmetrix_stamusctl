use leptos::prelude::*;

#[component]
pub fn EmptyState(
    #[prop(optional, into)] title: Option<String>,
    #[prop(optional, into)] text: Option<String>,
) -> impl IntoView {
    let title = title.unwrap_or_else(|| "Aucune donnée sur cette période".into());
    let text =
        text.unwrap_or_else(|| "Vérifiez la période ou le jeu de données sélectionné.".into());
    view! {
        <div class="empty-state" role="status">
            <p class="empty-state__title">{title}</p>
            <p class="empty-state__text">{text}</p>
        </div>
    }
}

#[component]
pub fn LoadingBar() -> impl IntoView {
    view! {
        <div class="loading-bar" role="progressbar" aria-label="Chargement en cours">
            <span class="loading-bar__fill"></span>
        </div>
    }
}

#[component]
pub fn ErrorBanner(#[prop(into)] message: String) -> impl IntoView {
    view! {
        <div class="error-banner" role="alert">
            <strong>"Erreur : "</strong>
            {message}
        </div>
    }
}

#[component]
pub fn NotFound() -> impl IntoView {
    view! {
        <EmptyState
            title="Page introuvable"
            text="Utilisez les onglets pour revenir à la carte."
        />
    }
}
