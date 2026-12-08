//! Netmetrix design system (`nmx-ds`) ported to Leptos.
//!
//! Styles live in `styles/` (tokens, page base, components); no font files
//! are shipped — the font stacks fall back to system fonts.

mod components;
pub use components::*;

/// Crate-relative stylesheet paths that netmap-web links, in cascade order.
pub fn stylesheet_paths() -> [&'static str; 3] {
    [
        "styles/tokens.css",
        "styles/page-base.css",
        "styles/components.css",
    ]
}
