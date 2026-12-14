use std::collections::BTreeMap;

use gpui_kit::base::motion::{Transition, spring, transition};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::chart::BarChart;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{Icon, IconName};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, Corners, Div, Hsla, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled, Window, div, linear_color_stop, px,
};

use crate::app::{ChartKind, DashboardApp, PerfMetric};
use crate::format::{fmt_bytes, fmt_int, fmt_ms};
use crate::i18n::{Copy, Lang};
use crate::telemetry::TimeBucket;
use crate::theme::{Palette, TypographyExt as _, palette, space};
use crate::views::smooth_area::{AreaDatum, SmoothAreaChart};
use crate::views::sparkline::{SparklineStyle, render_sparkline};

fn metric_meta(m: PerfMetric, p: &Palette, l: Lang) -> (&'static str, Hsla, &'static str) {
    match m {
        PerfMetric::ContextSaved => (Copy::context_saved(l), p.cyan, "MB"),
        PerfMetric::Commands => (
            Copy::throughput(l),
            p.green,
            match l {
                Lang::Zh => "条",
                Lang::En => "cmds",
                Lang::Ja => "件",
            },
        ),
        PerfMetric::TurnsAvoided => (
            Copy::turns_avoided(l),
            p.purple,
            match l {
                Lang::Zh => "轮",
                Lang::En => "turns",
                Lang::Ja => "回",
            },
        ),
        PerfMetric::Failures => (
            Copy::failures(l),
            p.danger,
            match l {
                Lang::Zh => "次",
                Lang::En => "jobs",
                Lang::Ja => "件",
            },
        ),
        PerfMetric::Spills => (
            Copy::spills(l),
            p.amber,
            match l {
                Lang::Zh => "次",
                Lang::En => "events",
                Lang::Ja => "件",
            },
        ),
    }
}

fn bucket_val(b: &TimeBucket, m: PerfMetric) -> f64 {
    match m {
        PerfMetric::ContextSaved => b.bytes_saved as f64 / (1024.0 * 1024.0),
        PerfMetric::Commands => b.commands as f64,
        PerfMetric::TurnsAvoided => b.turns_avoided as f64,
        PerfMetric::Failures => b.failures as f64,
        PerfMetric::Spills => b.spills as f64,
    }
}

fn tick_fmt(v: f64, m: PerfMetric) -> String {
    match m {
        PerfMetric::ContextSaved => format!("{v:.1}M"),
        _ => format!("{v:.0}"),
    }
}

fn split_num_unit(formatted: String) -> (String, String) {
    match formatted.rsplit_once(' ') {
        Some((num, unit)) => (num.to_owned(), unit.to_owned()),
        None => (formatted, String::new()),
    }
}

/// Argus-style Performance page: Spring-gliding Sparkline Rail + Rounded Plot Frame + Open Specs.
pub fn render_performance_view(
    app: &DashboardApp,
    window: &mut Window,
    cx: &mut Context<DashboardApp>,
) -> Div {
    let p = palette(app.theme);
    let l = app.lang;
    let t = &app.snapshot.totals;
    let buckets = &app.snapshot.buckets;

    let rail_items: [(PerfMetric, String); 5] = [
        (
            PerfMetric::ContextSaved,
            format!("{} · {:.1}x", fmt_bytes(t.bytes_saved), t.compression_ratio),
        ),
        (PerfMetric::Commands, Copy::n_cmds(l, t.commands)),
        (
            PerfMetric::TurnsAvoided,
            Copy::turns_ceiling(l, t.turns_avoided),
        ),
        (
            PerfMetric::Failures,
            format!("{} / {}", fmt_int(t.failed_jobs), fmt_int(t.timed_out_jobs)),
        ),
        (
            PerfMetric::Spills,
            format!("{} / {}", fmt_int(t.spills), fmt_int(t.host_spill_risks)),
        ),
    ];

    let (active_title, active_col, active_unit) = metric_meta(app.perf_metric, &p, l);
    let accent_y = spring(
        "perf-rail-y",
        px(app.perf_metric.index() as f32 * 62.0 + 20.0),
        cx.theme().motion_tokens().spring_move,
        window,
        cx,
    );
    let accent_col = transition(
        "perf-rail-col",
        active_col,
        Transition::new(cx.theme().motion_tokens().duration_fast),
        window,
        cx,
    );

    let mut rail = div()
        .w(px(248.0))
        .flex_shrink_0()
        .relative()
        .flex()
        .flex_col()
        .gap(px(4.0));

    for (idx, (metric, summary)) in rail_items.into_iter().enumerate() {
        let (title, color, _) = metric_meta(metric, &p, l);
        let active = app.perf_metric == metric;
        let series: Vec<f64> = buckets.iter().map(|b| bucket_val(b, metric)).collect();
        rail = rail.child(
            div()
                .id(SharedString::from(format!("perf-rail-{idx}")))
                .h(px(58.0))
                .pl(px(12.0))
                .pr(px(8.0))
                .py(px(8.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .bg(if active {
                    p.layer_strong
                } else {
                    gpui_kit::transparent_black()
                })
                .border_1()
                .border_color(if active {
                    p.stroke_strong
                } else {
                    gpui_kit::transparent_black()
                })
                .hover(|s| if active { s } else { s.bg(p.hover) })
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_perf_metric(metric, cx);
                }))
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .ty_body()
                                .font_weight(if active {
                                    gpui_kit::FontWeight::MEDIUM
                                } else {
                                    gpui_kit::FontWeight::NORMAL
                                })
                                .text_color(p.fg)
                                .child(title),
                        )
                        .child(
                            div()
                                .ty_meta()
                                .text_color(p.fg_muted)
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(summary),
                        ),
                )
                .child(
                    div()
                        .w(px(76.0))
                        .h(px(40.0))
                        .flex_shrink_0()
                        .rounded(px(3.0))
                        .bg(p.bg.opacity(0.45))
                        .border_1()
                        .border_color(color.opacity(0.42))
                        .overflow_hidden()
                        .child(render_sparkline(
                            series,
                            SparklineStyle {
                                color,
                                stroke_px: 1.4,
                                fill_top_alpha: 0.24,
                                pad_top_ratio: 0.16,
                            },
                        )),
                ),
        );
    }

    // Flush-left spring-gliding active indicator bar.
    rail = rail.child(
        div()
            .absolute()
            .left(px(0.0))
            .top(accent_y)
            .w(px(3.0))
            .h(px(18.0))
            .rounded(px(2.0))
            .bg(accent_col),
    );

    let points: Vec<AreaDatum> = buckets
        .iter()
        .map(|b| AreaDatum {
            label: b.label.clone(),
            value: bucket_val(b, app.perf_metric),
            commands: b.commands,
            turns_avoided: b.turns_avoided,
            bytes_saved: b.bytes_saved,
            sent_b: b.sent_b,
            failures: b.failures,
            spills: b.spills,
        })
        .collect();

    let fg = p.fg;
    let fg_muted = p.fg_muted;
    let metric = app.perf_metric;

    let chart_el = if points.is_empty() {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .ty_body()
            .text_color(p.fg_muted)
            .child(Copy::no_activity(l))
            .into_any_element()
    } else {
        match app.chart_kind {
            ChartKind::Area => SmoothAreaChart::new("perf-area-chart", points, active_col)
                .appear_key(app.chart_epoch)
                .unit_label(active_unit)
                .y_tick_format(move |v| tick_fmt(v, metric))
                .tooltip_content(move |d, _, _| {
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .ty_meta()
                        .child(
                            div()
                                .ty_cell()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(fg)
                                .child(d.label.clone()),
                        )
                        .child(div().text_color(fg_muted).child(Copy::tip_bytes(
                            l,
                            &fmt_bytes(d.bytes_saved),
                            &fmt_bytes(d.sent_b),
                        )))
                        .child(div().text_color(fg_muted).child(Copy::tip_counts(
                            l,
                            d.commands,
                            d.turns_avoided,
                            d.failures,
                            d.spills,
                        )))
                })
                .into_any_element(),
            ChartKind::Bar => BarChart::new(points)
                .id("perf-bar-chart")
                .band(|d| d.label.clone())
                .value(|d| d.value)
                .max_band_width(px(44.0))
                .padding_inner(0.32)
                .name(active_title)
                .fill_gradient(move |_, _, _| {
                    [
                        linear_color_stop(active_col.opacity(0.30), 0.0),
                        linear_color_stop(active_col, 1.0),
                    ]
                })
                .corner_radii(Corners {
                    top_left: px(4.0),
                    top_right: px(4.0),
                    bottom_left: px(1.0),
                    bottom_right: px(1.0),
                })
                .value_axis(true)
                .value_tick_format(move |v| tick_fmt(v, metric))
                .grid(true)
                .appear(true)
                .appear_key(app.chart_epoch)
                .tooltip_content(move |d, _, _| {
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .ty_meta()
                        .child(
                            div()
                                .ty_cell()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(fg)
                                .child(d.label.clone()),
                        )
                        .child(div().text_color(fg_muted).child(Copy::tip_bytes(
                            l,
                            &fmt_bytes(d.bytes_saved),
                            &fmt_bytes(d.sent_b),
                        )))
                        .child(div().text_color(fg_muted).child(Copy::tip_counts(
                            l,
                            d.commands,
                            d.turns_avoided,
                            d.failures,
                            d.spills,
                        )))
                })
                .into_any_element(),
        }
    };

    let mut per_day: BTreeMap<chrono::NaiveDate, u64> = BTreeMap::new();
    for b in buckets.iter().filter(|b| b.events > 0) {
        if let Some(d) = b.day {
            *per_day.entry(d).or_default() += b.events;
        }
    }
    let drill_days: Vec<_> = per_day.into_iter().collect();

    let kind_ix = match app.chart_kind {
        ChartKind::Area => 0,
        ChartKind::Bar => 1,
    };
    let kind_switcher = TabBar::new("perf-chart-kind")
        .segmented()
        .xsmall()
        .w(px(124.0))
        .flex_shrink_0()
        .selected_index(kind_ix)
        .on_click(cx.listener(|this, ix: &usize, _, cx| {
            let kind = if *ix == 1 {
                ChartKind::Bar
            } else {
                ChartKind::Area
            };
            this.set_chart_kind(kind, cx);
        }))
        .child(Tab::new().flex_1().label(Copy::chart_area(l)))
        .child(Tab::new().flex_1().label(Copy::chart_bar(l)));

    let peak_bytes = buckets.iter().map(|b| b.bytes_saved).max().unwrap_or(0);
    let peak_cmds = buckets.iter().map(|b| b.commands).max().unwrap_or(0);

    let stat_block = |label: &str, val: String, unit: String| {
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(
                div()
                    .ty_meta()
                    .text_color(p.fg_muted)
                    .child(label.to_owned()),
            )
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap_1()
                    .child(div().ty_kpi().text_color(p.fg).child(val))
                    .when(!unit.is_empty(), |el| {
                        el.child(div().ty_meta().text_color(p.fg_muted).child(unit))
                    }),
            )
    };

    let spec_line = |label: &str, val: String| {
        div()
            .flex()
            .items_center()
            .gap_3()
            .ty_cell()
            .child(
                div()
                    .w(px(110.0))
                    .flex_shrink_0()
                    .text_color(p.fg_muted)
                    .child(label.to_owned()),
            )
            .child(div().text_color(p.fg).child(val))
    };

    let granularity = if app.filter.drill_date.is_some()
        || app.filter.window == crate::telemetry::TimeWindow::H24
    {
        match l {
            Lang::Zh => "按小时分布",
            Lang::En => "Hourly",
            Lang::Ja => "時間別",
        }
    } else {
        match l {
            Lang::Zh => "按日分布",
            Lang::En => "Daily",
            Lang::Ja => "日別",
        }
    };

    let (saved_num, saved_unit) = split_num_unit(fmt_bytes(t.bytes_saved));
    let (peak_num, peak_unit) = split_num_unit(fmt_bytes(peak_bytes));

    let mut detail = div()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .rounded(px(8.0))
        .bg(p.layer)
        .border_1()
        .border_color(p.stroke)
        .px_5()
        .py_4()
        .flex()
        .flex_col()
        .gap_3p5()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(div().ty_title().text_color(p.fg).child(active_title))
                        .child(kind_switcher)
                        .when_some(app.filter.drill_date, |el, d| {
                            el.child(
                                Button::new("perf-back-range")
                                    .xsmall()
                                    .outline()
                                    .label(format!("{} ({d})", Copy::back_to_range(l)))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.filter.drill_date = None;
                                        this.recompute(cx);
                                    })),
                            )
                        }),
                )
                .child(div().ty_body().text_color(p.fg_muted).child(format!(
                    "{} · {granularity}",
                    Copy::window_label(app.filter.window, l),
                ))),
        )
        .child(div().flex_1().min_h(px(210.0)).w_full().child(chart_el));

    if !drill_days.is_empty() && app.filter.drill_date.is_none() {
        let mut row = div().flex().flex_wrap().items_center().gap_1p5().child(
            div()
                .mr_1p5()
                .flex()
                .items_center()
                .gap_1()
                .ty_meta()
                .text_color(p.fg_faint)
                .child(Icon::new(IconName::Info).size(px(12.0)))
                .child(Copy::drill_hint(l)),
        );
        for (idx, (day, evs)) in drill_days.into_iter().enumerate() {
            let lbl = format!("{} · {evs}", day.format("%m-%d"));
            row = row.child(
                Button::new(SharedString::from(format!("perf-drill-{idx}")))
                    .xsmall()
                    .ghost()
                    .bg(p.control)
                    .border_1()
                    .border_color(p.stroke)
                    .rounded(px(5.0))
                    .ty_meta()
                    .text_color(p.fg_muted)
                    .label(lbl)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.filter.drill_date = Some(day);
                        this.recompute(cx);
                    })),
            );
        }
        detail = detail.child(row);
    }

    detail = detail.child(
        div()
            .pt_2()
            .flex()
            .gap_8()
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap_3p5()
                    .child(
                        div()
                            .flex()
                            .gap_5()
                            .child(stat_block(Copy::col_saved(l), saved_num, saved_unit))
                            .child(stat_block(
                                match l {
                                    Lang::Zh => "峰值节省",
                                    Lang::En => "Peak saved",
                                    Lang::Ja => "最大削減",
                                },
                                peak_num,
                                peak_unit,
                            ))
                            .child(stat_block(
                                Copy::compression(l),
                                format!("{:.1}x", t.compression_ratio),
                                String::new(),
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_5()
                            .child(stat_block(
                                Copy::latency(l),
                                format!("{} / {}", fmt_ms(t.median_ms), fmt_ms(t.p95_ms)),
                                String::new(),
                            ))
                            .child(stat_block(
                                Copy::native_pct(l),
                                format!("{:.1}", t.builtin_pct),
                                "%".to_owned(),
                            ))
                            .child(stat_block(
                                match l {
                                    Lang::Zh => "峰值命令",
                                    Lang::En => "Peak cmds",
                                    Lang::Ja => "最大コマンド",
                                },
                                fmt_int(peak_cmds),
                                String::new(),
                            )),
                    ),
            )
            .child(
                div()
                    .w(px(248.0))
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(spec_line(
                        match l {
                            Lang::Zh => "调用事件",
                            Lang::En => "Events",
                            Lang::Ja => "イベント",
                        },
                        fmt_int(t.events),
                    ))
                    .child(spec_line(Copy::throughput(l), fmt_int(t.commands)))
                    .child(spec_line(
                        "Batch / DAG",
                        format!("{} / {}", fmt_int(t.batches), fmt_int(t.dag_batches)),
                    ))
                    .child(spec_line(
                        match l {
                            Lang::Zh => "网页缓存命中",
                            Lang::En => "Web hits / cached",
                            Lang::Ja => "Web キャッシュ",
                        },
                        format!("{} / {}", fmt_int(t.web_hits), fmt_int(t.web_cached)),
                    ))
                    .child(spec_line(
                        Copy::failures(l),
                        format!("{} / {}", fmt_int(t.failed_jobs), fmt_int(t.timed_out_jobs)),
                    ))
                    .child(spec_line(
                        Copy::spills(l),
                        format!("{} / {}", fmt_int(t.spills), fmt_int(t.host_spill_risks)),
                    )),
            ),
    );

    div()
        .size_full()
        .px(px(space::PAGE_X))
        .flex()
        .gap(px(space::PERF_GAP))
        .min_h_0()
        .child(rail)
        .child(detail)
}
