//! Canvas colours and fonts, read from the design-system CSS tokens.
//!
//! Canvas 2D cannot use `var(--token)`, so the computed values are read once
//! with `getComputedStyle` and cached; the graph view re-reads them when the
//! `data-theme` attribute changes. The token → role mapping is pure.

use super::model::Fill;

/// Every token the graph view reads.
pub const TOKENS: [&str; 14] = [
    "--border-default",
    "--text-muted",
    "--border-strong",
    "--nmx-green-700",
    "--nmx-green-600",
    "--nmx-green-500",
    "--nmx-green-400",
    "--accent",
    "--status-crit",
    "--text-body",
    "--text-strong",
    "--surface-card",
    "--font-body",
    "--font-mono",
];

/// Colours and font stacks for one theme.
#[derive(Clone, Debug, PartialEq)]
pub struct Palette {
    /// Internal hosts (`--text-muted`, ink ramp).
    pub internal: String,
    /// External hosts and links (`--border-strong`, ink ramp).
    pub external: String,
    pub edge: String,
    /// Top talkers by ramp step: green 700, 600, 500, 400.
    pub top: [String; 4],
    /// Selection.
    pub accent: String,
    /// Alerted hosts (ring + "Alerte" word).
    pub crit: String,
    pub label: String,
    /// Hovered node ring and rank labels.
    pub strong: String,
    /// Halo behind labels.
    pub halo: String,
    /// Dashed outlines of the Networks boxes (`--border-default`).
    pub border: String,
    pub font_body: String,
    pub font_mono: String,
}

/// Used only if a token is missing (stylesheet not loaded).
const MISSING: &str = "gray";

impl Palette {
    /// Builds the palette from a token lookup (`--name` → computed value).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Palette {
        let tok = |name: &str, fallback: &str| {
            get(name)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| fallback.to_string())
        };
        let c = |name: &str| tok(name, MISSING);
        Palette {
            internal: c("--text-muted"),
            external: c("--border-strong"),
            edge: c("--border-strong"),
            top: [
                c("--nmx-green-700"),
                c("--nmx-green-600"),
                c("--nmx-green-500"),
                c("--nmx-green-400"),
            ],
            accent: c("--accent"),
            crit: c("--status-crit"),
            label: c("--text-body"),
            strong: c("--text-strong"),
            halo: c("--surface-card"),
            border: c("--border-default"),
            font_body: tok("--font-body", "system-ui, sans-serif"),
            font_mono: tok("--font-mono", "ui-monospace, monospace"),
        }
    }

    pub fn fill(&self, f: Fill) -> &str {
        match f {
            Fill::Internal => &self.internal,
            Fill::External => &self.external,
            Fill::Top(step) => &self.top[usize::from(step).min(3)],
        }
    }
}

/// Reads the tokens from the document root's computed style.
pub fn read() -> Palette {
    let style = web_sys::window().and_then(|w| {
        let root = w.document()?.document_element()?;
        w.get_computed_style(&root).ok().flatten()
    });
    Palette::from_lookup(|name| style.as_ref().and_then(|s| s.get_property_value(name).ok()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn light() -> HashMap<&'static str, &'static str> {
        HashMap::from([
            ("--text-muted", " #6c6f72"),
            ("--border-default", "#d9dcde"),
            ("--border-strong", "#9a9d9f"),
            ("--nmx-green-700", "#5c7d38"),
            ("--nmx-green-600", "#729946"),
            ("--nmx-green-500", "#84bd46"),
            ("--nmx-green-400", "#9bca67"),
            ("--accent", "#84bd46"),
            ("--status-crit", "#e5484d"),
            ("--text-body", "#2a2b2c"),
            ("--text-strong", "#18191a"),
            ("--surface-card", "#ffffff"),
            ("--font-body", "'Aptos', system-ui, sans-serif"),
            ("--font-mono", "'Aptos Mono', 'JetBrains Mono', monospace"),
        ])
    }

    #[test]
    fn maps_tokens_to_roles_trimmed() {
        let t = light();
        let p = Palette::from_lookup(|k| t.get(k).map(|v| v.to_string()));
        assert_eq!(p.internal, "#6c6f72", "computed values are trimmed");
        assert_eq!(p.fill(Fill::Internal), "#6c6f72");
        assert_eq!(p.fill(Fill::External), "#9a9d9f");
        assert_eq!(p.fill(Fill::Top(0)), "#5c7d38");
        assert_eq!(p.fill(Fill::Top(3)), "#9bca67");
        assert_eq!(p.fill(Fill::Top(9)), "#9bca67", "out of range clamps");
        assert_eq!(p.accent, "#84bd46");
        assert_eq!(p.crit, "#e5484d");
        assert_eq!(p.halo, "#ffffff");
        assert_eq!(p.border, "#d9dcde");
        assert!(p.font_mono.contains("JetBrains Mono"));
        for name in TOKENS {
            assert!(t.contains_key(name), "{name} covered by the fixture");
        }
    }

    #[test]
    fn missing_or_blank_tokens_fall_back() {
        let p = Palette::from_lookup(|k| (k == "--accent").then(|| "  ".to_string()));
        assert_eq!(p.accent, MISSING);
        assert_eq!(p.top[2], MISSING);
        assert!(p.font_body.contains("sans-serif"));
        assert!(p.font_mono.contains("monospace"));
    }
}
