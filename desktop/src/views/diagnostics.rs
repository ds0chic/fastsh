use gpui_kit::base::motion::spring;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{Icon, IconName};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, Div, Hsla, InteractiveElement as _, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled, Window, div, px,
};

use crate::app::{DashboardApp, TraceCategory, TraceStatus};
use crate::format::{fmt_bytes, fmt_int, fmt_ms};
use crate::i18n::Copy;
use crate::telemetry::{MetricEvent, client_display_name};
use crate::theme::{Palette, TypographyExt as _, palette, space};
use crate::views::table_sort::{TraceSortCol, filter_and_sort_traces};
use crate::views::{alerts_strip, surface_card, trace_inspector};

fn tool_icon_and_color(ev: &MetricEvent, p: &Palette) -> (IconName, Hsla) {
    if ev.web_hits > 0 {
        (IconName::Globe, p.green)
    } else if matches!(ev.tool.as_str(), "batch" | "run_batch") {
        (IconName::PanelRight, p.purple)
    } else if ev.tool == "session" {
        (IconName::SquareTerminal, p.amber)
    } else {
        (IconName::SquareTerminal, p.cyan)
    }
}

fn col_header(p: &Palette, width: f32, top: String, bottom: &'static str, pad_x: f32) -> Div {
    div()
        .w(px(width))
        .px(px(pad_x))
        .flex_shrink_0()
        .flex()
        .flex_col()
        .items_end()
        .child(
            div()
                .ty_section()
                .text_color(p.fg)
                .whitespace_nowrap()
                .child(top),
        )
        .child(
            div()
                .ty_table_hdr()
                .text_color(p.fg_muted)
                .whitespace_nowrap()
                .child(bottom),
        )
}

struct SortColSpec {
    col: TraceSortCol,
    width: f32,
    top: Option<String>,
    bottom: &'static str,
    pad_x: f32,
}

fn sort_col_header(
    app: &DashboardApp,
    p: &Palette,
    spec: SortColSpec,
    cx: &mut Context<DashboardApp>,
) -> gpui_kit::Stateful<Div> {
    let SortColSpec {
        col,
        width,
        top,
        bottom,
        pad_x,
    } = spec;
    let active = app.trace_sort.col == col;
    let arrow = app.trace_sort.indicator(col);
    let label = if arrow.is_empty() {
        bottom.to_owned()
    } else {
        format!("{bottom} {arrow}")
    };
    let mut header = div()
        .id(SharedString::from(format!("trace-sort-{col:?}")))
        .w(px(width))
        .px(px(pad_x))
        .flex_shrink_0()
        .cursor_pointer()
        .rounded(px(4.0))
        .hover(|s| s.bg(p.hover))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.trace_sort.toggle(col);
            cx.notify();
        }))
        .flex()
        .flex_col()
        .items_end();

    if let Some(top_str) = top {
        header = header.child(
            div()
                .ty_section()
                .text_color(p.fg)
                .whitespace_nowrap()
                .child(top_str),
        );
    }
    header.child(
        div()
            .ty_table_hdr()
            .text_color(if active { p.accent } else { p.fg_muted })
            .whitespace_nowrap()
            .child(label),
    )
}

/// Unified Traces & Anomalies page: Top Collapsible Alerts + Bottom Split Trace Table & Inspector.
pub fn render_diagnostics_view(
    app: &DashboardApp,
    window: &mut Window,
    cx: &mut Context<DashboardApp>,
) -> Div {
    let p = palette(app.theme);
    let l = app.lang;
    let t = &app.snapshot.totals;
    let (traces, total_matched) = filter_and_sort_traces(app, 200);

    let max_saved = traces
        .iter()
        .map(|(_, ev)| ev.effective_raw_b.saturating_sub(ev.sent_b))
        .max()
        .unwrap_or(1)
        .max(1);
    let max_ms = traces.iter().map(|(_, ev)| ev.ms).max().unwrap_or(1).max(1);

    let cat_ix = match app.trace_category {
        TraceCategory::All => 0,
        TraceCategory::Shell => 1,
        TraceCategory::Web => 2,
        TraceCategory::Batch => 3,
        TraceCategory::Session => 4,
    };
    let cat_switcher = TabBar::new("trace-cat")
        .segmented()
        .xsmall()
        .w(px(268.0))
        .flex_shrink_0()
        .border_1()
        .border_color(p.stroke)
        .rounded(px(6.0))
        .selected_index(cat_ix)
        .on_click(cx.listener(|this, ix: &usize, _, cx| {
            this.trace_category = match *ix {
                1 => TraceCategory::Shell,
                2 => TraceCategory::Web,
                3 => TraceCategory::Batch,
                4 => TraceCategory::Session,
                _ => TraceCategory::All,
            };
            cx.notify();
        }))
        .child(Tab::new().flex_1().label(Copy::trace_cat(0, l)))
        .child(Tab::new().flex_1().label(Copy::trace_cat(1, l)))
        .child(Tab::new().flex_1().label(Copy::trace_cat(2, l)))
        .child(Tab::new().flex_1().label(Copy::trace_cat(3, l)))
        .child(Tab::new().flex_1().label(Copy::trace_cat(4, l)));

    let st_ix = match app.trace_status {
        TraceStatus::All => 0,
        TraceStatus::Issues => 1,
        TraceStatus::Spills => 2,
    };
    let status_switcher = TabBar::new("trace-status")
        .segmented()
        .xsmall()
        .w(px(164.0))
        .flex_shrink_0()
        .border_1()
        .border_color(p.stroke)
        .rounded(px(6.0))
        .selected_index(st_ix)
        .on_click(cx.listener(|this, ix: &usize, _, cx| {
            this.trace_status = match *ix {
                1 => TraceStatus::Issues,
                2 => TraceStatus::Spills,
                _ => TraceStatus::All,
            };
            cx.notify();
        }))
        .child(Tab::new().flex_1().label(Copy::trace_status(0, l)))
        .child(Tab::new().flex_1().label(Copy::trace_status(1, l)))
        .child(Tab::new().flex_1().label(Copy::trace_status(2, l)));

    let mut rows_col = div()
        .id("trace-table-scroll")
        .flex_1()
        .min_h_0()
        .overflow_y_scrollbar()
        .flex()
        .flex_col()
        .py_1();

    if traces.is_empty() {
        rows_col = rows_col.child(
            div()
                .flex_1()
                .py_8()
                .flex()
                .items_center()
                .justify_center()
                .ty_body()
                .text_color(p.fg_muted)
                .child(Copy::no_traces(l)),
        );
    } else {
        for (row_idx, (ledger_idx, ev)) in traces.iter().enumerate() {
            let ledger_idx = *ledger_idx;
            let ev_ts = ev.ts;
            let selected = app.selected_trace == Some((ledger_idx, ev_ts));
            let saved = ev.effective_raw_b.saturating_sub(ev.sent_b);
            let trim_pct = if ev.effective_raw_b > 0 {
                ((saved as f64 * 100.0) / ev.effective_raw_b as f64).round() as u64
            } else {
                0
            };
            let saved_heat = saved as f32 / max_saved as f32;
            let ms_heat = (ev.ms as f32 / max_ms as f32).min(1.0);
            let (icon_name, icon_col) = tool_icon_and_color(ev, &p);
            let ops_text = if ev.ops.is_empty() {
                ev.tool.as_str().to_owned()
            } else {
                ev.ops
                    .iter()
                    .take(3)
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(" | ")
            };
            let fail_n = ev.failed.max(ev.timed_out);
            let status_cell = if fail_n > 0 {
                let text = if ev.timed_out > 0 && ev.timed_out == fail_n {
                    Copy::trace_timeout(l, ev.timed_out)
                } else {
                    Copy::trace_fail(l, fail_n)
                };
                div()
                    .ty_cell()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(p.danger)
                    .child(text)
            } else if ev.spilled || ev.host_spill_risk {
                div()
                    .ty_cell()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(p.amber)
                    .child(Copy::trace_spill(l))
            } else {
                div()
                    .ty_cell()
                    .text_color(p.fg_faint)
                    .child(Copy::trace_ok(l))
            };

            rows_col =
                rows_col.child(
                    div()
                        .id(SharedString::from(format!("trace-row-{row_idx}")))
                        .w_full()
                        .h(px(space::ROW_H))
                        .flex_shrink_0()
                        .cursor_pointer()
                        .bg(if selected {
                            p.accent.opacity(0.14)
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .hover(|s| if selected { s } else { s.bg(p.hover) })
                        .flex()
                        .items_center()
                        .pl(px(4.0))
                        .pr_4()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let key = (ledger_idx, ev_ts);
                            if this.selected_trace == Some(key) {
                                this.selected_trace = None;
                            } else {
                                this.selected_trace = Some(key);
                                this.show_inspector = true;
                            }
                            cx.notify();
                        }))
                        .child(div().w(px(3.0)).h(px(18.0)).mr(px(9.0)).rounded(px(99.0)).bg(
                            if selected {
                                p.accent
                            } else {
                                gpui_kit::transparent_black()
                            },
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .pr_2()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(Icon::new(icon_name).size(px(13.0)).text_color(icon_col))
                                .child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .ty_mono()
                                        .text_color(p.fg)
                                        .child(ops_text),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .ty_meta()
                                        .text_color(p.fg_faint)
                                        .child(ev.project.as_str().to_owned()),
                                ),
                        )
                        .child(
                            div()
                                .w(px(96.0))
                                .flex_shrink_0()
                                .ty_cell()
                                .text_color(p.fg_muted)
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(client_display_name(&ev.client).into_owned()),
                        )
                        .child(
                            div()
                                .w(px(70.0))
                                .flex_shrink_0()
                                .px_2()
                                .flex()
                                .justify_end()
                                .ty_cell()
                                .text_color(if trim_pct > 0 { p.green } else { p.fg_faint })
                                .child(if trim_pct > 0 {
                                    format!("-{trim_pct}%")
                                } else {
                                    "—".to_owned()
                                }),
                        )
                        .child(
                            div()
                                .w(px(86.0))
                                .h_full()
                                .flex_shrink_0()
                                .px_2()
                                .bg(p.heat(saved_heat))
                                .flex()
                                .items_center()
                                .justify_end()
                                .ty_cell()
                                .font_weight(if saved > 0 {
                                    gpui_kit::FontWeight::MEDIUM
                                } else {
                                    gpui_kit::FontWeight::NORMAL
                                })
                                .text_color(if saved > 0 { p.fg } else { p.fg_faint })
                                .child(fmt_bytes(saved)),
                        )
                        .child(
                            div()
                                .w(px(78.0))
                                .h_full()
                                .flex_shrink_0()
                                .px_2()
                                .bg(if ev.ms >= 5000 {
                                    p.danger_heat(1.0)
                                } else {
                                    p.heat(ms_heat * 0.65)
                                })
                                .flex()
                                .items_center()
                                .justify_end()
                                .ty_cell()
                                .text_color(if ev.ms >= 5000 { p.danger } else { p.fg_muted })
                                .child(fmt_ms(ev.ms)),
                        )
                        .child(
                            div()
                                .w(px(66.0))
                                .flex_shrink_0()
                                .px_2()
                                .flex()
                                .justify_end()
                                .child(status_cell),
                        )
                        .child(
                            div()
                                .w(px(78.0))
                                .flex_shrink_0()
                                .px_2()
                                .flex()
                                .justify_end()
                                .ty_cell()
                                .text_color(p.fg_faint)
                                .child(Copy::rel_time(ev.ts, app.snapshot.now_ms, l)),
                        ),
                );
        }
    }

    let count_label = if total_matched > traces.len() {
        format!(
            "{} / {} {}",
            fmt_int(traces.len() as u64),
            fmt_int(total_matched as u64),
            Copy::tab_trace(l)
        )
    } else {
        format!("{} {}", fmt_int(total_matched as u64), Copy::tab_trace(l))
    };

    let hdr_saved = sort_col_header(
        app,
        &p,
        SortColSpec {
            col: TraceSortCol::BytesSaved,
            width: 86.0,
            top: Some(fmt_bytes(t.bytes_saved)),
            bottom: Copy::col_saved(l),
            pad_x: 8.0,
        },
        cx,
    );
    let hdr_latency = sort_col_header(
        app,
        &p,
        SortColSpec {
            col: TraceSortCol::Latency,
            width: 78.0,
            top: Some(fmt_ms(t.median_ms)),
            bottom: Copy::col_latency(l),
            pad_x: 8.0,
        },
        cx,
    );
    let hdr_time = sort_col_header(
        app,
        &p,
        SortColSpec {
            col: TraceSortCol::Time,
            width: 78.0,
            top: None,
            bottom: Copy::col_time(l),
            pad_x: 8.0,
        },
        cx,
    );

    let table_pane = surface_card(p.layer, p.stroke)
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(
            div()
                .px_4()
                .py_2p5()
                .border_b_1()
                .border_color(p.stroke)
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2p5()
                        .child(div().ty_section().text_color(p.fg).child(count_label))
                        .child(cat_switcher)
                        .child(div().w(px(1.0)).h(px(16.0)).mx_0p5().bg(p.stroke))
                        .child(status_switcher),
                )
                .child(
                    div()
                        .w(px(220.0))
                        .child(Input::new(&app.trace_input).xsmall().cleanable(true)),
                ),
        )
        .child(
            div()
                .px_4()
                .py_2p5()
                .border_b_1()
                .border_color(p.stroke)
                .flex()
                .items_end()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .ty_table_hdr()
                        .text_color(p.fg_muted)
                        .child(Copy::col_ops(l)),
                )
                .child(
                    div()
                        .w(px(96.0))
                        .flex_shrink_0()
                        .ty_table_hdr()
                        .text_color(p.fg_muted)
                        .child(Copy::chip_host(l)),
                )
                .child(col_header(
                    &p,
                    70.0,
                    format!("{:.1}x", t.compression_ratio),
                    Copy::col_ratio(l),
                    8.0,
                ))
                .child(hdr_saved)
                .child(hdr_latency)
                .child(col_header(
                    &p,
                    66.0,
                    {
                        let total_jobs = t.builtin_jobs + t.external_jobs;
                        let ok_pct = if total_jobs > 0 {
                            ((total_jobs - t.failed_jobs) as f64 * 100.0 / total_jobs as f64)
                                .clamp(0.0, 100.0)
                        } else {
                            100.0
                        };
                        format!("{ok_pct:.1}%")
                    },
                    Copy::col_status(l),
                    8.0,
                ))
                .child(hdr_time),
        )
        .child(rows_col);

    let reveal: f32 = spring(
        "diag-inspector-reveal",
        if app.show_inspector { 1.0_f32 } else { 0.0_f32 },
        cx.theme().motion_tokens().spring_control,
        window,
        cx,
    );

    let mut split = div().flex_1().min_h_0().flex().child(table_pane);
    if app.show_inspector || reveal > 0.01 {
        let clamped = reveal.clamp(0.0, 1.0);
        split = split.child(
            div()
                .w(px((space::INSPECTOR_W + space::PANEL_GAP) * clamped))
                .h_full()
                .pl(px(space::PANEL_GAP * clamped))
                .flex_shrink_0()
                .min_h_0()
                .flex()
                .flex_col()
                .overflow_hidden()
                .opacity(clamped)
                .child(trace_inspector::render_trace_inspector(app, cx)),
        );
    }

    div()
        .size_full()
        .px(px(space::PAGE_X))
        .flex()
        .flex_col()
        .gap(px(space::PANEL_GAP))
        .min_h_0()
        .when_some(
            alerts_strip::render_alerts_strip(app, &p, l, cx),
            |el, s| el.child(s),
        )
        .child(split)
}
