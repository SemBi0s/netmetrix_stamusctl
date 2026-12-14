use leptos::prelude::*;
use leptos::tachys::view::RenderHtml;
use nmx_ds::*;

fn html(v: impl RenderHtml) -> String {
    v.to_html()
}

#[test]
fn button_variants_classes() {
    for (v, vn) in [
        (ButtonVariant::Primary, "primary"),
        (ButtonVariant::Secondary, "secondary"),
        (ButtonVariant::Outline, "outline"),
        (ButtonVariant::Ghost, "ghost"),
        (ButtonVariant::Danger, "danger"),
    ] {
        for (s, sn) in [(Size::Sm, "sm"), (Size::Md, "md"), (Size::Lg, "lg")] {
            let h = html(view! { <Button variant=v size=s>"Go"</Button> });
            assert!(h.contains("nmx-btn "), "{h}");
            assert!(h.contains(&format!("nmx-btn--{vn}")), "{h}");
            assert!(h.contains(&format!("nmx-btn--{sn}")), "{h}");
            assert!(!h.contains("disabled"), "{h}");
        }
    }
    let h = html(view! { <Button disabled=true full_width=true>"x"</Button> });
    assert!(h.contains("disabled"), "{h}");
    assert!(h.contains("nmx-btn--full"), "{h}");
    assert!(h.contains("nmx-btn--primary") && h.contains("nmx-btn--md"));
}

#[test]
fn badge_tone_and_dot() {
    let h = html(view! { <Badge tone=Tone::Ok>"OK"</Badge> });
    assert!(
        h.contains("nmx-badge--ok") && h.contains("nmx-badge--soft"),
        "{h}"
    );
    assert!(!h.contains("nmx-badge__dot"));
    let h = html(view! { <Badge tone=Tone::Crit variant=BadgeVariant::Solid dot=true>"X"</Badge> });
    assert!(
        h.contains("nmx-badge--crit") && h.contains("nmx-badge--solid"),
        "{h}"
    );
    assert!(h.contains("nmx-badge__dot"), "{h}");
}

#[test]
fn card_classes() {
    let h = html(view! { <Card accent=true interactive=true elevation=Elevation::Lg>"c"</Card> });
    assert!(
        h.contains("nmx-card--lg")
            && h.contains("nmx-card--accent")
            && h.contains("nmx-card--interactive"),
        "{h}"
    );
    let h = html(view! { <Card padding="8px".to_string()>"c"</Card> });
    assert!(
        h.contains("padding:8px") || h.contains("padding: 8px"),
        "{h}"
    );
}

#[test]
fn metric_stat_delta_colour() {
    let h = html(view! {
        <MetricStat label="Latence" value="12" unit="ms" delta="+3" trend=Trend::Up good_when=GoodWhen::Down />
    });
    assert!(h.contains("nmx-metric__delta--crit"), "{h}");
    assert!(h.contains("nmx-mono"), "{h}");
    let h = html(view! {
        <MetricStat label="Débit" value="12" delta="+3" trend=Trend::Up good_when=GoodWhen::Up />
    });
    assert!(h.contains("nmx-metric__delta--ok"), "{h}");
    let h = html(view! { <MetricStat label="a" value="1" delta="0" /> });
    assert!(h.contains("nmx-metric__delta--flat"), "{h}");
    // delta text lives inside a .nmx-mono element
    let start = h.find("nmx-metric__delta").unwrap();
    assert!(h[start..].contains("nmx-mono") || h[..start].rfind("nmx-mono").is_some());
    let h = html(view! { <MetricStat label="a" value="1" /> });
    assert!(!h.contains("nmx-metric__delta"), "{h}");
}

#[test]
fn status_dot_has_label_text() {
    let h = html(view! { <StatusDot status=Status::Warn label="Dégradé" pulse=true /> });
    assert!(h.contains("Dégradé"), "{h}");
    assert!(
        h.contains("nmx-status--warn") && h.contains("nmx-status__ping"),
        "{h}"
    );
}

#[test]
fn input_error_replaces_helper() {
    let value = RwSignal::new(String::new());
    let err = RwSignal::new(Some("Champ requis".to_string()));
    let h = html(view! { <Input label="Nom" value=value helper="Aide" error=err id="n" /> });
    assert!(h.contains("Champ requis"), "{h}");
    assert!(!h.contains("Aide"), "{h}");
    assert!(h.contains("aria-invalid=\"true\""), "{h}");
    let h = html(view! { <Input label="Nom" value=value helper="Aide" id="n" /> });
    assert!(h.contains("Aide") && !h.contains("aria-invalid"), "{h}");
    assert!(h.contains("for=\"n\""), "{h}");
}

#[test]
fn switch_role_and_state() {
    let on = RwSignal::new(true);
    let h = html(view! { <Switch checked=on label="Actif" /> });
    assert!(
        h.contains("role=\"switch\"") && h.contains("aria-checked=\"true\""),
        "{h}"
    );
    on.set(false);
    let h = html(view! { <Switch checked=on /> });
    assert!(h.contains("aria-checked=\"false\""), "{h}");
}

#[test]
fn tabs_active_and_count() {
    let v = RwSignal::new("b".to_string());
    let items = vec![
        TabItem {
            id: "a".into(),
            label: "Hôtes".into(),
            count: None,
        },
        TabItem {
            id: "b".into(),
            label: "Flux".into(),
            count: Some(42),
        },
    ];
    let h = html(view! { <Tabs items=items value=v /> });
    assert_eq!(h.matches("aria-selected=\"true\"").count(), 1, "{h}");
    assert_eq!(h.matches("aria-selected=\"false\"").count(), 1, "{h}");
    assert!(
        h.contains("role=\"tablist\"") && h.contains("nmx-tabs__count"),
        "{h}"
    );
    assert!(h.contains(">42<"), "{h}");
}

#[test]
fn stylesheet_paths_listed() {
    assert!(stylesheet_paths().contains(&"styles/tokens.css"));
    assert!(stylesheet_paths().contains(&"styles/components.css"));
}
