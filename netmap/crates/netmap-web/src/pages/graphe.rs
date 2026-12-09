use super::Placeholder;
use crate::api;
use crate::i18n::fmt_count;
use crate::shell::{
    common::{EmptyState, ErrorBanner, LoadingBar},
    use_app,
};
use leptos::prelude::*;
use netmap_types::GraphResponse;

#[component]
pub fn GraphPage() -> impl IntoView {
    let app = use_app();
    let graph = LocalResource::new(move || {
        app.tick.track();
        let st = app.state.get();
        async move { api::get::<GraphResponse>("/graph", &st).await }
    });
    view! {
        <Placeholder title="Graphe">
            {move || match graph.get() {
                None => view! { <LoadingBar /> }.into_any(),
                Some(Err(e)) => view! { <ErrorBanner message=e.message() /> }.into_any(),
                Some(Ok(g)) if g.nodes.is_empty() => view! { <EmptyState /> }.into_any(),
                Some(Ok(g)) => {
                    view! {
                        <p>
                            <span class="mono">{fmt_count(g.nodes.len() as u64)}</span>
                            " nœuds · "
                            <span class="mono">{fmt_count(g.edges.len() as u64)}</span>
                            " liens"
                        </p>
                    }
                        .into_any()
                }
            }}
        </Placeholder>
    }
}
