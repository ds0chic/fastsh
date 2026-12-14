use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, IconName, Placement};
use gpui_kit::{
    Context, Div, Hsla, InteractiveElement as _, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled, div, px, relative,
};

use crate::app::DashboardApp;
use crate::format::{fmt_bytes, fmt_ms};
use crate::i18n::{Copy, Lang};
use crate::telemetry::{MetricEvent, client_display_name};
use crate::theme::{Palette, TypographyExt as _, palette, space};
use crate::views::sparkline::{SparklineStyle, render_sparkline};
use crate::views::surface_card;

#[derive(Clone, Copy)]
enum ValueStyle {
    Sans,
    Mono,
}

fn kv_row(p: &Palette, label: &str, value: String, style: ValueStyle) -> Div {
    let val = div()
        .flex_1()
        .min_w_0()
        .text_color(p.fg)
        .whitespace_nowrap()
        .overflow_hidden()
        .text_ellipsis()
        .child(value);
    let styled_val = match style {
        ValueStyle::Mono => val.ty_mono(),
        ValueStyle::Sans => val.ty_cell(),
    };
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .w(px(86.0))
                .flex_shrink_0()
                .ty_cell()
                .text_color(p.fg_muted)
                .child(label.to_owned()),
        )
        .child(styled_val)
}

fn render_trace_summary(
    app: &DashboardApp,
    p: &Palette,
    l: Lang,
    cx: &mut Context<DashboardApp>,
) -> Div {
    let events = app.reader.events();

    let mut slow_sec = div().flex().flex_col().gap_1().child(
        div()
            .px_2()
            .ty_section()
            .text_color(p.fg)
            .pb_0p5()
            .child(Copy::slowest_top_title(l)),
    );

    for (pos, &idx) in app.snapshot.slowest_top5.iter().enumerate() {
        let Some(ev) = events.get(idx) else {
            continue;
        };
        let ts = ev.ts;
        let op = ev
            .ops
            .first()
            .map(String::as_str)
            .unwrap_or(ev.tool.as_str())
            .to_owned();
        slow_sec = slow_sec.child(
            div()
                .id(SharedString::from(format!("insp-slow-{pos}")))
                .cursor_pointer()
                .px_2()
                .py_1p5()
                .rounded(px(5.0))
                .hover(|s| s.bg(p.hover))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.selected_trace = Some((idx, ts));
                    cx.notify();
                }))
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .ty_cell()
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .text_color(p.fg_muted)
                        .child(format!("{op} · {}", ev.project)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(if ev.ms >= 5000 { p.danger } else { p.amber })
                        .child(fmt_ms(ev.ms)),
                ),
        );
    }

    let mut fail_sec = div().flex().flex_col().gap_1().child(
        div()
            .px_2()
            .ty_section()
            .text_color(p.fg)
            .pb_0p5()
            .child(Copy::recent_fail_title(l)),
    );

    if app.snapshot.recent_failures.is_empty() {
        fail_sec = fail_sec.child(
            div()
                .px_2()
                .ty_cell()
                .text_color(p.fg_faint)
                .child(Copy::no_alerts(l)),
        );
    } else {
        for (pos, &idx) in app.snapshot.recent_failures.iter().enumerate() {
            let Some(ev) = events.get(idx) else {
                continue;
            };
            let ts = ev.ts;
            let op = ev
                .ops
                .first()
                .map(String::as_str)
                .unwrap_or(ev.tool.as_str())
                .to_owned();
            let fail_n = ev.failed.max(ev.timed_out);
            let fail_lbl = if ev.timed_out > 0 && ev.timed_out == fail_n {
                Copy::trace_timeout(l, ev.timed_out)
            } else {
                Copy::trace_fail(l, fail_n)
            };
            fail_sec = fail_sec.child(
                div()
                    .id(SharedString::from(format!("insp-fail-{pos}")))
                    .cursor_pointer()
                    .px_2()
                    .py_1p5()
                    .rounded(px(5.0))
                    .hover(|s| s.bg(p.hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected_trace = Some((idx, ts));
                        cx.notify();
                    }))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .ty_cell()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_color(p.fg_muted)
                            .child(format!("{op} · {}", ev.project)),
                    )
                    .child(div().flex_shrink_0().text_color(p.danger).child(fail_lbl)),
            );
        }
    }

    surface_card(p.layer, p.stroke)
        .w(px(space::INSPECTOR_W))
        .flex_1()
        .h_full()
        .flex_shrink_0()
        .min_h_0()
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(
            div()
                .px_4()
                .pt_3p5()
                .pb_2p5()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .size(px(17.0))
                        .text_color(p.amber),
                )
                .child(
                    div()
                        .ty_panel_title()
                        .text_color(p.fg)
                        .child(Copy::diag_inspector_title(l)),
                ),
        )
        .child(
            div()
                .id("diag-insp-summary-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scrollbar()
                .px_2()
                .pt_1()
                .pb_4()
                .flex()
                .flex_col()
                .gap_5()
                .child(slow_sec)
                .child(fail_sec),
        )
}

fn render_trace_detail(
    app: &DashboardApp,
    ev: &MetricEvent,
    p: &Palette,
    l: Lang,
    cx: &mut Context<DashboardApp>,
) -> Div {
    let saved = ev.effective_raw_b.saturating_sub(ev.sent_b);
    let trim_pct = if ev.effective_raw_b > 0 {
        ((saved as f64 * 100.0) / ev.effective_raw_b as f64).round() as u64
    } else {
        0
    };
    let cid = ev.client.as_str().to_owned();
    let proj = ev.project.as_str().to_owned();
    let sig_copy = ev.op_sig.as_str().to_owned();
    let ops_full = if ev.ops.is_empty() {
        ev.tool.as_str().to_owned()
    } else {
        ev.ops.join(" | ")
    };
    let ops_copy = ops_full.as_str().to_owned();
    let fail_n = ev.failed.max(ev.timed_out);
    let timeout_suffix = if ev.timed_out > 0 {
        format!(" ({} {})", Copy::timeout_short(l), ev.timed_out)
    } else {
        String::new()
    };

    let saved_series: Vec<f64> = app
        .snapshot
        .buckets
        .iter()
        .map(|b| b.bytes_saved as f64)
        .collect();
    let cmd_series: Vec<f64> = app
        .snapshot
        .buckets
        .iter()
        .map(|b| b.commands as f64)
        .collect();

    let kpi_tile = |title: &str, value: String, accent: Hsla, series: Vec<f64>| {
        div()
            .flex_1()
            .min_w_0()
            .h(px(72.0))
            .rounded(px(6.0))
            .bg(p.layer_strong)
            .border_1()
            .border_color(p.stroke)
            .overflow_hidden()
            .relative()
            .child(
                div()
                    .absolute()
                    .right(px(0.0))
                    .bottom(px(0.0))
                    .w(relative(0.66))
                    .h(px(34.0))
                    .child(render_sparkline(
                        series,
                        SparklineStyle {
                            color: accent,
                            stroke_px: 1.3,
                            fill_top_alpha: 0.22,
                            pad_top_ratio: 0.16,
                        },
                    )),
            )
            .child(
                div()
                    .relative()
                    .px_3()
                    .py_2p5()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .ty_meta()
                            .text_color(p.fg_muted)
                            .child(title.to_owned()),
                    )
                    .child(div().ty_kpi().text_color(p.fg).child(value)),
            )
    };

    let mut sig_row = kv_row(
        p,
        Copy::chip_sig(l),
        ev.op_sig.as_str().to_owned(),
        ValueStyle::Mono,
    );
    if !sig_copy.is_empty() {
        sig_row = sig_row.child(
            Button::new("copy-op-sig")
                .xsmall()
                .ghost()
                .w(px(22.0))
                .h(px(22.0))
                .icon(Icon::new(IconName::Copy).size(px(12.0)))
                .text_color(p.fg_muted)
                .tooltip(Copy::copied(l))
                .tooltip_placement(Placement::Left)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.copy_text(sig_copy.as_str().to_owned(), window, cx);
                })),
        );
    }

    surface_card(p.layer, p.stroke)
        .w(px(space::INSPECTOR_W))
        .flex_1()
        .h_full()
        .flex_shrink_0()
        .min_h_0()
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(
            div()
                .px_4()
                .pt_3p5()
                .pb_2p5()
                .flex()
                .items_start()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .ty_panel_title()
                                .text_color(p.fg)
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(proj.as_str().to_owned()),
                        )
                        .child(div().ty_meta().text_color(p.fg_muted).child(format!(
                            "{} · {}",
                            client_display_name(&cid),
                            ev.tool
                        ))),
                )
                .child(
                    Button::new("insp-close")
                        .small()
                        .ghost()
                        .w(px(26.0))
                        .h(px(26.0))
                        .icon(Icon::new(IconName::Close).size(px(13.0)))
                        .text_color(p.fg_muted)
                        .tooltip("Esc")
                        .tooltip_placement(Placement::Bottom)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.selected_trace = None;
                            cx.notify();
                        })),
                ),
        )
        .child(
            div()
                .id("inspector-detail-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scrollbar()
                .px_4()
                .py_2p5()
                .flex()
                .flex_col()
                .gap_3p5()
                .child(
                    div()
                        .flex()
                        .gap_2p5()
                        .child(kpi_tile(
                            Copy::col_saved(l),
                            format!("{} (-{trim_pct}%)", fmt_bytes(saved)),
                            p.cyan,
                            saved_series,
                        ))
                        .child(kpi_tile(
                            Copy::col_latency(l),
                            fmt_ms(ev.ms),
                            if ev.ms >= 5000 { p.danger } else { p.amber },
                            cmd_series,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(kv_row(
                            p,
                            Copy::chip_host(l),
                            client_display_name(&cid).into_owned(),
                            ValueStyle::Sans,
                        ))
                        .child(kv_row(
                            p,
                            Copy::chip_project(l),
                            proj.as_str().to_owned(),
                            ValueStyle::Sans,
                        ))
                        .child(sig_row)
                        .child(kv_row(
                            p,
                            Copy::col_status(l),
                            format!(
                                "{} jobs ({}/{}) · {} {}{}",
                                ev.jobs,
                                ev.builtin,
                                ev.external,
                                Copy::fail_short(l),
                                fail_n,
                                timeout_suffix
                            ),
                            ValueStyle::Sans,
                        ))
                        .child(kv_row(
                            p,
                            Copy::col_saved(l),
                            format!(
                                "{} → {}",
                                fmt_bytes(ev.effective_raw_b),
                                fmt_bytes(ev.sent_b)
                            ),
                            ValueStyle::Sans,
                        ))
                        .child(kv_row(
                            p,
                            match l {
                                Lang::Zh => "最慢步骤",
                                Lang::En => "Slowest",
                                Lang::Ja => "最遅",
                            },
                            format!(
                                "{} ({})",
                                ev.slowest_op.as_deref().unwrap_or("—"),
                                fmt_ms(ev.slowest_ms)
                            ),
                            ValueStyle::Sans,
                        ))
                        .child(kv_row(
                            p,
                            Copy::col_time(l),
                            Copy::rel_time(ev.ts, app.snapshot.now_ms, l),
                            ValueStyle::Sans,
                        )),
                )
                .child(
                    div()
                        .p_2p5()
                        .rounded(px(6.0))
                        .bg(p.layer_strong)
                        .border_1()
                        .border_color(p.stroke)
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .ty_meta()
                                        .text_color(p.fg_faint)
                                        .child(Copy::col_ops(l)),
                                )
                                .child(
                                    Button::new("copy-ops-cmd")
                                        .xsmall()
                                        .ghost()
                                        .w(px(22.0))
                                        .h(px(22.0))
                                        .icon(Icon::new(IconName::Copy).size(px(12.0)))
                                        .text_color(p.fg_muted)
                                        .tooltip(Copy::copied(l))
                                        .tooltip_placement(Placement::Left)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.copy_text(
                                                ops_copy.as_str().to_owned(),
                                                window,
                                                cx,
                                            );
                                        })),
                                ),
                        )
                        .child(div().ty_mono().text_color(p.fg_muted).child(ops_full)),
                ),
        )
        .child(
            div()
                .px_4()
                .py_3()
                .flex()
                .gap_2p5()
                .child(
                    Button::new("insp-filter-host")
                        .flex_1()
                        .h(px(32.0))
                        .primary()
                        .label(Copy::filter_by(
                            l,
                            Copy::chip_host(l),
                            &client_display_name(&ev.client),
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_client_filter(cid.as_str().to_owned(), cx);
                        })),
                )
                .child(
                    Button::new("insp-filter-proj")
                        .flex_1()
                        .h(px(32.0))
                        .secondary()
                        .label(Copy::filter_by(l, Copy::chip_project(l), &ev.project))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_project_filter(proj.as_str().to_owned(), cx);
                        })),
                ),
        )
}

/// Diagnostics right panel: Selected Trace Detail or Slowest/Failures summary.
pub fn render_trace_inspector(app: &DashboardApp, cx: &mut Context<DashboardApp>) -> Div {
    let p = palette(app.theme);
    let l = app.lang;

    let selected_ev = app
        .selected_trace
        .and_then(|(idx, ts)| app.reader.events().get(idx).filter(|ev| ev.ts == ts));

    match selected_ev {
        Some(ev) => render_trace_detail(app, ev, &p, l, cx),
        None => render_trace_summary(app, &p, l, cx),
    }
}
