use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::{
    Context, Div, InteractiveElement as _, ParentElement as _, StatefulInteractiveElement as _,
    Styled, div, px,
};

use crate::app::DashboardApp;
use crate::i18n::Copy;
use crate::telemetry::client_display_name;
use crate::theme::{TypographyExt as _, palette, space};
use crate::views::pill_badge;

/// Global dismissible filter bar displayed across all tabs when filters are active.
pub fn render_filter_bar(app: &DashboardApp, cx: &mut Context<DashboardApp>) -> Option<Div> {
    let p = palette(app.theme);
    let l = app.lang;
    let has = app.filter.client.is_some()
        || app.filter.project.is_some()
        || app.filter.drill_date.is_some()
        || app.trace_sig.is_some();
    if !has {
        return None;
    }

    let mut chips = div()
        .w_full()
        .px(px(space::PAGE_X))
        .py_1p5()
        .bg(p.layer)
        .border_b_1()
        .border_color(p.stroke)
        .flex()
        .flex_wrap()
        .items_center()
        .gap_2();

    if let Some(ref c) = app.filter.client {
        let lbl = format!("{}: {} ×", Copy::chip_host(l), client_display_name(c));
        chips = chips.child(
            div()
                .id("chip-client")
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.filter.client = None;
                    this.recompute(cx);
                }))
                .child(pill_badge(
                    lbl,
                    p.accent,
                    p.soft(p.accent),
                    p.accent.opacity(0.35),
                )),
        );
    }
    if let Some(ref proj) = app.filter.project {
        let lbl = format!("{}: {proj} ×", Copy::chip_project(l));
        chips = chips.child(
            div()
                .id("chip-project")
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.filter.project = None;
                    this.recompute(cx);
                }))
                .child(pill_badge(
                    lbl,
                    p.cyan,
                    p.soft(p.cyan),
                    p.cyan.opacity(0.35),
                )),
        );
    }
    if let Some(day) = app.filter.drill_date {
        let lbl = format!("{}: {day} ×", Copy::chip_day(l));
        chips = chips.child(
            div()
                .id("chip-day")
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.filter.drill_date = None;
                    this.recompute(cx);
                }))
                .child(pill_badge(
                    lbl,
                    p.purple,
                    p.soft(p.purple),
                    p.purple.opacity(0.35),
                )),
        );
    }
    if let Some(ref sig) = app.trace_sig {
        let lbl = format!("{}: {sig} ×", Copy::chip_sig(l));
        chips = chips.child(
            div()
                .id("chip-sig")
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.trace_sig = None;
                    cx.notify();
                }))
                .child(pill_badge(
                    lbl,
                    p.danger,
                    p.soft(p.danger),
                    p.danger.opacity(0.35),
                )),
        );
    }

    Some(
        chips.child(
            Button::new("btn-clear-filters")
                .xsmall()
                .ghost()
                .ty_meta()
                .text_color(p.fg_muted)
                .label(Copy::clear_all(l))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.clear_all_filters(cx);
                })),
        ),
    )
}
