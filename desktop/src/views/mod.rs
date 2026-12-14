pub mod alerts_strip;
pub mod chrome;
pub mod diagnostics;
pub mod estimator;
pub mod filter_bar;
pub mod inspector;
pub mod overview;
pub mod performance;
pub mod projects;
pub mod smooth_area;
pub mod sparkline;
pub mod table_sort;
pub mod trace_inspector;
pub mod vitals;

use gpui_kit::{Div, Hsla, ParentElement, SharedString, Styled, div, px};

use crate::theme::TypographyExt as _;

/// Compact pill badge with soft tinted background and crisp border.
pub fn pill_badge(label: impl Into<SharedString>, fg: Hsla, bg: Hsla, border: Hsla) -> Div {
    div()
        .px_2()
        .py(px(1.5))
        .rounded(px(5.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .ty_micro()
        .text_color(fg)
        .child(label.into())
}

/// Argus-style Fluent glass layer card.
pub fn surface_card(bg: Hsla, border: Hsla) -> Div {
    div()
        .rounded(px(8.0))
        .bg(bg)
        .border_1()
        .border_color(border)
}
