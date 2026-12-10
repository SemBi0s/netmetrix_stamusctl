use super::use_app;
use crate::api;
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use leptos_router::hooks::use_navigate;
use netmap_types::SearchHit;
use nmx_ds::Input;
use std::net::IpAddr;

fn encode_q(s: &str) -> String {
    js_sys::encode_uri_component(s).into()
}

#[component]
pub fn SearchBox() -> impl IntoView {
    let app = use_app();
    let navigate = use_navigate();
    let value = RwSignal::new(String::new());
    let open = RwSignal::new(false);

    let hits = LocalResource::new(move || {
        let q = value.get().trim().to_string();
        async move {
            if q.len() < 2 {
                return Ok(Vec::<SearchHit>::new());
            }
            TimeoutFuture::new(200).await; // debounce: stale runs are dropped by the resource
            api::get::<Vec<SearchHit>>(
                &format!("/search?q={}", encode_q(&q)),
                &app.state.get_untracked(),
            )
            .await
        }
    });

    let go = {
        let navigate = navigate.clone();
        Callback::new(move |ip: String| {
            value.set(String::new());
            open.set(false);
            let q = app.state.get_untracked().for_page("hotes").to_query();
            let path = format!("/hotes/{ip}");
            navigate(
                &if q.is_empty() {
                    path
                } else {
                    format!("{path}?{q}")
                },
                Default::default(),
            );
        })
    };

    let on_keydown = move |ev: leptos::ev::KeyboardEvent| match ev.key().as_str() {
        "Enter" => {
            let v = value.get_untracked().trim().to_string();
            if let Ok(ip) = v.parse::<IpAddr>() {
                go.run(ip.to_string());
            } else if let Some(h) = hits
                .get()
                .and_then(|h| h.ok())
                .and_then(|h| h.into_iter().next())
            {
                go.run(h.ip);
            }
        }
        "Escape" => open.set(false),
        _ => {}
    };

    view! {
        <div class="search" on:keydown=on_keydown on:focusin=move |_| open.set(true)>
            <Input value=value placeholder="Rechercher une IP, un nom, une adresse MAC" id="nmx-search" />
            <Show when=move || open.get() && (value.get().trim().len() >= 2)>
                <ul class="search__list" role="listbox">
                    {move || match hits.get() {
                        None => view! { <li class="search__item search__item--muted">"Recherche…"</li> }.into_any(),
                        Some(Err(e)) => {
                            view! { <li class="search__item search__item--muted" role="alert">{e.message()}</li> }
                                .into_any()
                        }
                        Some(Ok(h)) if h.is_empty() => {
                            view! { <li class="search__item search__item--muted">"Aucun résultat."</li> }.into_any()
                        }
                        Some(Ok(h)) => h
                            .into_iter()
                            .map(|hit| {
                                let ip = hit.ip.clone();
                                view! {
                                    <li role="option">
                                        <button type="button" class="search__item" on:click=move |_| go.run(ip.clone())>
                                            <span class="mono">{hit.ip}</span>
                                            <span>{hit.label}</span>
                                            <span class="search__kind">{hit.matched}</span>
                                        </button>
                                    </li>
                                }
                            })
                            .collect_view()
                            .into_any(),
                    }}
                </ul>
            </Show>
        </div>
    }
}
