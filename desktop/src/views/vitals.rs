use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, Div, Hsla, InteractiveElement as _, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled, div, linear_color_stop, linear_gradient, px, relative,
};

use crate::app::{ActiveTab, DashboardApp, PerfMetric};
use crate::format::{fmt_bytes, fmt_duration_sec, fmt_int, fmt_ms, fmt_tokens, fmt_usd};
use crate::i18n::Copy;
use crate::theme::{Palette, TypographyExt as _, palette, space};
use crate::views::sparkline::{SparklineStyle, render_sparkline};

struct VitalCardSpec {
    id: &'static str,
    color: Hsla,
    label: &'static str,
    ceiling: String,
    figure: String,
    unit: String,
    sub: String,
    series: Vec<f64>,
}

fn split_bytes_parts(b: u64) -> (String, String) {
    let formatted = fmt_bytes(b);
    match formatted.rsplit_once(' ') {
        Some((num, unit)) => (num.to_owned(), unit.to_owned()),
        None => (formatted, String::new()),
    }
}

#[derive(Clone, Copy)]
enum CellEdge {
    Inner,
    Last,
}

fn render_vital_cell(
    p: &Palette,
    spec: VitalCardSpec,
    edge: CellEdge,
    on_click: impl Fn(&mut DashboardApp, &mut Context<DashboardApp>) + 'static,
    cx: &mut Context<DashboardApp>,
) -> gpui_kit::Stateful<Div> {
    let VitalCardSpec {
        id,
        color,
        label,
        ceiling,
        figure,
        unit,
        sub,
        series,
    } = spec;

    div()
        .id(SharedString::from(id))
        .flex_1()
        .min_w_0()
        .h_full()
        .when(matches!(edge, CellEdge::Inner), |el| {
            el.border_r_1().border_color(p.stroke)
        })
        .hover(|s| s.bg(p.hover))
        .cursor_pointer()
        .overflow_hidden()
        .relative()
        .on_click(cx.listener(move |this, _, _, cx| on_click(this, cx)))
        .child(
            div()
                .absolute()
                .left(px(14.0))
                .right(px(14.0))
                .bottom(px(8.0))
                .h(px(28.0))
                .child(render_sparkline(
                    series,
                    SparklineStyle {
                        color,
                        stroke_px: 1.5,
                        fill_top_alpha: 0.22,
                        pad_top_ratio: 0.14,
                    },
                )),
        )
        .child(
            div()
                .absolute()
                .inset_0()
                .child(
                    div()
                        .absolute()
                        .top(px(20.5))
                        .left_0()
                        .right_0()
                        .h(px(1.0))
                        .bg(linear_gradient(
                            90.0,
                            linear_color_stop(color.opacity(0.0), 0.42),
                            linear_color_stop(color.opacity(0.30), 0.74),
                        )),
                )
                .child(
                    div()
                        .absolute()
                        .top(px(3.0))
                        .right(px(16.0))
                        .ty_meta()
                        .text_color(p.fg_muted)
                        .whitespace_nowrap()
                        .child(ceiling),
                ),
        )
        .child(
            div()
                .relative()
                .size_full()
                .pt(px(11.0))
                .px(px(16.0))
                .flex()
                .flex_col()
                .gap(px(5.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .h(px(17.0))
                        .text_size(px(12.0))
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(p.fg_muted)
                        .whitespace_nowrap()
                        .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(color))
                        .child(label),
                )
                .child(
                    div()
                        .flex()
                        .items_baseline()
                        .child(div().ty_hero().text_color(p.fg).child(figure))
                        .when(!unit.is_empty(), |el| {
                            el.child(
                                div()
                                    .ml(px(3.0))
                                    .text_size(px(15.0))
                                    .text_color(p.fg_muted)
                                    .child(unit),
                            )
                        }),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .line_height(relative(1.4))
                        .text_color(p.fg_muted)
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(sub),
                ),
        )
}

/// Argus-style unified 5-segment Vitals ribbon with flush bottom-right monotone sparklines.
pub fn render_vitals_band(app: &DashboardApp, cx: &mut Context<DashboardApp>) -> Div {
    let p = palette(app.theme);
    let l = app.lang;
    let anim = &app.anim;
    let t = &app.snapshot.totals;
    let est = &app.snapshot.savings_estimate;
    let buckets = &app.snapshot.buckets;

    let sp = &app.savings_params;
    let (ctx_num, ctx_unit) = split_bytes_parts(anim.bytes_saved.round() as u64);
    let ctx_series: Vec<f64> = buckets.iter().map(|b| b.bytes_saved as f64).collect();
    let cost_series: Vec<f64> = buckets
        .iter()
        .map(|b| {
            (b.shell_trimmed_b as f64) / sp.shell_bytes_per_token.max(1.0)
                + (b.web_trimmed_b as f64) / sp.web_bytes_per_token.max(1.0)
                + (b.turns_avoided as f64) * sp.turn_k_tokens * 1000.0
        })
        .collect();
    let time_series: Vec<f64> = buckets
        .iter()
        .map(|b| {
            (b.turns_avoided as f64) * sp.turn_s + (b.builtin_jobs as f64) * (sp.spawn_ms / 1000.0)
        })
        .collect();
    let cmd_series: Vec<f64> = buckets.iter().map(|b| b.commands as f64).collect();
    let health_series: Vec<f64> = buckets
        .iter()
        .map(|b| (b.failures + b.spills) as f64)
        .collect();

    let tok = fmt_tokens(est.total_tokens);
    let money_sub = if est.blended {
        format!(
            "{tok} tok · {}–{}",
            fmt_usd(est.low_usd),
            fmt_usd(est.high_usd)
        )
    } else {
        Copy::tokens_tune(l, &tok)
    };

    let success_pct = if t.builtin_jobs + t.external_jobs > 0 {
        let total = (t.builtin_jobs + t.external_jobs) as f64;
        ((total - t.failed_jobs as f64) * 100.0 / total).clamp(0.0, 100.0)
    } else {
        100.0
    };

    let card_ctx = render_vital_cell(
        &p,
        VitalCardSpec {
            id: "vital-ctx",
            color: p.cyan,
            label: Copy::context_saved(l),
            ceiling: format!("{:.1}x", t.compression_ratio),
            figure: ctx_num,
            unit: ctx_unit,
            sub: Copy::ctx_split(
                l,
                &fmt_bytes(t.web_trimmed_b),
                &fmt_bytes(t.shell_trimmed_b),
            ),
            series: ctx_series,
        },
        CellEdge::Inner,
        |this, cx| this.select_perf_metric(PerfMetric::ContextSaved, cx),
        cx,
    );

    let card_cost = render_vital_cell(
        &p,
        VitalCardSpec {
            id: "vital-cost",
            color: p.purple,
            label: Copy::money_saved(l),
            ceiling: format!(
                "{} ${:.2}/M",
                Copy::preset_name(est.preset_label, l),
                est.rate_per_m
            ),
            figure: fmt_usd(anim.money_usd),
            unit: String::new(),
            sub: money_sub,
            series: cost_series,
        },
        CellEdge::Inner,
        |this, cx| this.toggle_estimator(cx),
        cx,
    );

    let card_time = render_vital_cell(
        &p,
        VitalCardSpec {
            id: "vital-time",
            color: p.amber,
            label: Copy::time_saved(l),
            ceiling: format!("{} {:.0}%", Copy::native_pct(l), t.builtin_pct),
            figure: fmt_duration_sec(anim.time_sec),
            unit: String::new(),
            sub: Copy::hero_time_sub(l, t.builtin_jobs, t.batches),
            series: time_series,
        },
        CellEdge::Inner,
        |this, cx| this.select_perf_metric(PerfMetric::TurnsAvoided, cx),
        cx,
    );

    let card_cmds = render_vital_cell(
        &p,
        VitalCardSpec {
            id: "vital-cmds",
            color: p.green,
            label: Copy::throughput(l),
            ceiling: Copy::turns_ceiling(l, t.turns_avoided),
            figure: fmt_int(anim.commands.round() as u64),
            unit: match l {
                crate::i18n::Lang::Zh => "条".to_owned(),
                crate::i18n::Lang::En => "cmds".to_owned(),
                crate::i18n::Lang::Ja => "件".to_owned(),
            },
            sub: Copy::turns_sub(l, t.commands, t.events),
            series: cmd_series,
        },
        CellEdge::Inner,
        |this, cx| this.select_perf_metric(PerfMetric::Commands, cx),
        cx,
    );

    let card_health = render_vital_cell(
        &p,
        VitalCardSpec {
            id: "vital-health",
            color: p.rose,
            label: Copy::health_rate(l),
            ceiling: format!("P95 {}", fmt_ms(t.p95_ms)),
            figure: format!("{success_pct:.1}"),
            unit: "%".to_owned(),
            sub: Copy::health_sub(l, t.failed_jobs, t.spill_events),
            series: health_series,
        },
        CellEdge::Last,
        |this, cx| this.select_tab(ActiveTab::Diagnostics, cx),
        cx,
    );

    div()
        .w_full()
        .h(px(space::VITALS_H))
        .rounded(px(8.0))
        .bg(p.layer)
        .border_1()
        .border_color(p.stroke)
        .overflow_hidden()
        .flex()
        .child(card_ctx)
        .child(card_cost)
        .child(card_time)
        .child(card_cmds)
        .child(card_health)
}
