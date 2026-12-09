//! Design-system gallery, mounted at `/_ds` only with the `dev-gallery` feature.

use leptos::prelude::*;

#[cfg(not(feature = "dev-gallery"))]
#[component]
pub fn DsGallery() -> impl IntoView {
    view! { <crate::shell::common::NotFound /> }
}

#[cfg(feature = "dev-gallery")]
#[component]
pub fn DsGallery() -> impl IntoView {
    use nmx_ds::*;
    let name = RwSignal::new(String::new());
    let on = RwSignal::new(true);
    let tab = RwSignal::new("a".to_string());
    let tabs = vec![
        TabItem {
            id: "a".into(),
            label: "Premier".into(),
            count: Some(3),
        },
        TabItem {
            id: "b".into(),
            label: "Second".into(),
            count: None,
        },
    ];
    view! {
        <section class="page gallery">
            <h1>"Design system"</h1>
            <Card>
                <h2>"Button"</h2>
                <div class="gallery__row">
                    <Button>"Primaire"</Button>
                    <Button variant=ButtonVariant::Secondary>"Secondaire"</Button>
                    <Button variant=ButtonVariant::Outline>"Contour"</Button>
                    <Button variant=ButtonVariant::Ghost>"Discret"</Button>
                    <Button variant=ButtonVariant::Danger>"Supprimer"</Button>
                </div>
            </Card>
            <Card>
                <h2>"Badge"</h2>
                <div class="gallery__row">
                    <Badge>"Neutre"</Badge>
                    <Badge tone=Tone::Accent>"Accent"</Badge>
                    <Badge tone=Tone::Ok dot=true>"Opérationnel"</Badge>
                    <Badge tone=Tone::Warn dot=true>"Dégradé"</Badge>
                    <Badge tone=Tone::Crit dot=true>"Critique"</Badge>
                    <Badge tone=Tone::Info>"Rejeu : capture.json"</Badge>
                </div>
            </Card>
            <Card elevation=Elevation::Md accent=true>
                <h2>"Card"</h2>
                <p>"Carte avec accent et élévation moyenne."</p>
            </Card>
            <Card>
                <h2>"MetricStat"</h2>
                <MetricStat label="Volume" value="1,72 Go" />
            </Card>
            <Card>
                <h2>"StatusDot"</h2>
                <div class="gallery__row">
                    <StatusDot status=Status::Ok label="Opérationnel" />
                    <StatusDot status=Status::Warn label="Dégradé" />
                    <StatusDot status=Status::Crit label="Critique" />
                </div>
            </Card>
            <Card>
                <h2>"Input"</h2>
                <Input value=name label="Nom" placeholder="Saisir un nom" helper="Aide contextuelle" />
            </Card>
            <Card>
                <h2>"Switch"</h2>
                <Switch checked=on label="Thème sombre" />
            </Card>
            <Card>
                <h2>"Tabs"</h2>
                <Tabs items=tabs value=tab />
            </Card>
        </section>
    }
}
