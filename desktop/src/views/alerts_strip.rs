use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::collapsible::Collapsible;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, IconName};
use gpui_kit::{
    Context, Div, InteractiveElement as _, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled, div, px,
};

use crate::app::DashboardApp;
use crate::i18n::{Copy, Lang};
use crate::telemetry::AlertSeverity;
use crate::theme::{Palette, TypographyExt as _};
use crate::views::surface_card;

/// Collapsible diagnostic alerts strip animated via `Collapsible::motion_id`.
pub fn render_alerts_strip(
    app: &DashboardApp,
    p: &Palette,
    l: Lang,
    cx: &mut Context<DashboardApp>,
) -> Option<Div> {
    let alerts = &app.snapshot.alerts;
    if alerts.is_empty() {
        return None;
    }

    let header_row = div()
        .px_4()
        .py_2p5()
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .id("diag-alerts-toggle")
                .cursor_pointer()
                .flex()
                .items_center()
                .gap_2()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_alerts_expanded(cx);
                }))
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .size(px(14.0))
                        .text_color(p.danger),
                )
                .child(div().ty_section().text_color(p.fg).child(format!(
                    "{} ({})",
                    Copy::tab_alerts(l),
                    alerts.len()
                )))
                .child(
                    Icon::new(if app.alerts_expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size(px(13.0))
                    .text_color(p.fg_muted),
                ),
        )
        .child(
            Button::new("btn-clear-alerts")
                .xsmall()
                .ghost()
                .label(Copy::clear_alerts(l))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.clear_alerts(window, cx);
                })),
        );

    let mut list = div()
        .id("diag-alerts-scroll")
        .max_h(px(140.0))
        .overflow_y_scrollbar()
        .border_t_1()
        .border_color(p.stroke)
        .py_1()
        .flex()
        .flex_col();

    for (idx, a) in alerts.iter().enumerate() {
        let tone = match a.severity {
            AlertSeverity::Error => p.danger,
            AlertSeverity::Warn => p.amber,
            AlertSeverity::Info => p.cyan,
        };
        let kind = a.kind.clone();
        let action_label = Copy::alert_action(&kind, l);
        list = list.child(
            div()
                .px_4()
                .py_1p5()
                .hover(|s| s.bg(p.hover))
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().w(px(6.0)).h(px(6.0)).rounded(px(99.0)).bg(tone))
                        .child(
                            div()
                                .flex_shrink_0()
                                .ty_meta()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(tone)
                                .child(Copy::severity(a.severity, l)),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .ty_cell()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(p.fg)
                                .child(Copy::alert_title(a, l)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .ty_cell()
                                .text_color(p.fg_muted)
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(Copy::alert_detail(a, l)),
                        ),
                )
                .child(
                    Button::new(SharedString::from(format!("alert-act-{idx}")))
                        .xsmall()
                        .ghost()
                        .text_color(p.accent)
                        .label(action_label)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.drill_alert(&kind, window, cx);
                        })),
                ),
        );
    }

    Some(
        surface_card(p.layer, p.stroke)
            .flex_shrink_0()
            .overflow_hidden()
            .child(
                Collapsible::new()
                    .open(app.alerts_expanded)
                    .motion_id("diag-alerts-collapsible")
                    .child(header_row)
                    .content(list),
            ),
    )
}
