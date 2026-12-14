use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, IconName, Placement};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, Div, Hsla, InteractiveElement as _, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled, div, px, relative,
};

use crate::app::{ActiveTab, DashboardApp};
use crate::format::{fmt_bytes, fmt_int, fmt_ms};
use crate::i18n::{Copy, Lang};
use crate::telemetry::ClientRow;
use crate::theme::{Palette, TypographyExt as _, palette, space};
use crate::views::sparkline::{SparklineStyle, render_sparkline};
use crate::views::surface_card;

#[derive(Clone, Copy)]
enum ValueStyle {
    Sans,
    Mono,
}

fn kv_row(p: &Palette, label: &str, value: String, style: ValueStyle) -> Div {
    let val_el = div()
        .flex_1()
        .min_w_0()
        .text_color(p.fg)
        .whitespace_nowrap()
        .overflow_hidden()
        .text_ellipsis()
        .child(value);
    let val_styled = match style {
        ValueStyle::Mono => val_el.ty_mono(),
        ValueStyle::Sans => val_el.ty_cell(),
    };
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .w(px(90.0))
                .flex_shrink_0()
                .ty_cell()
                .text_color(p.fg_muted)
                .child(label.to_owned()),
        )
        .child(val_styled)
}

fn argus_spec_row(p: &Palette, icon: IconName, tint: Hsla, title: String, sub: String) -> Div {
    div()
        .px_2()
        .flex()
        .items_center()
        .gap_2p5()
        .child(
            div()
                .w(px(30.0))
                .h(px(30.0))
                .flex_shrink_0()
                .rounded(px(6.0))
                .bg(p.soft(tint))
                .border_1()
                .border_color(tint.opacity(0.28))
                .flex()
                .items_center()
                .justify_center()
                .child(Icon::new(icon).size(px(14.0)).text_color(tint)),
        )
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_col()
                .gap(px(1.0))
                .child(
                    div()
                        .ty_cell()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(p.fg)
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(title),
                )
                .child(
                    div()
                        .ty_meta()
                        .text_color(p.fg_muted)
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(sub),
                ),
        )
}

fn render_hotspots_and_env(
    app: &DashboardApp,
    p: &Palette,
    l: Lang,
    cx: &mut Context<DashboardApp>,
) -> Div {
    let t = &app.snapshot.totals;
    let est = &app.snapshot.savings_estimate;
    let alerts_n = app.snapshot.alerts.len();

    let mut scroll = div()
        .id("inspector-env-scroll")
        .flex_1()
        .min_h_0()
        .overflow_y_scrollbar()
        .px_2()
        .pt_1()
        .pb_4()
        .flex()
        .flex_col()
        .gap_5();

    // Section 1: Alerts summary (open borderless Argus style)
    let mut alert_sec = div().flex().flex_col().gap_2().child(
        div()
            .px_2()
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .ty_section()
                    .text_color(if alerts_n > 0 { p.danger } else { p.fg })
                    .child(if alerts_n > 0 {
                        format!("{} ({alerts_n})", Copy::active_alerts_title(l))
                    } else {
                        Copy::active_alerts_title(l).to_owned()
                    }),
            )
            .when(alerts_n > 0, |el| {
                el.child(
                    Button::new("ov-insp-all-alerts")
                        .xsmall()
                        .ghost()
                        .text_color(p.accent)
                        .label(Copy::view_all_alerts(l, alerts_n))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.select_tab(ActiveTab::Diagnostics, cx);
                        })),
                )
            }),
    );

    if alerts_n == 0 {
        alert_sec = alert_sec.child(argus_spec_row(
            p,
            IconName::CircleCheck,
            p.green,
            Copy::no_alerts(l).to_owned(),
            Copy::healthy_ok(l).to_owned(),
        ));
    } else {
        for a in app.snapshot.alerts.iter().take(2) {
            let tone = match a.severity {
                crate::telemetry::AlertSeverity::Error => p.danger,
                crate::telemetry::AlertSeverity::Warn => p.amber,
                crate::telemetry::AlertSeverity::Info => p.cyan,
            };
            alert_sec = alert_sec.child(argus_spec_row(
                p,
                IconName::TriangleAlert,
                tone,
                Copy::alert_title(a, l),
                Copy::alert_detail(a, l),
            ));
        }
    }
    scroll = scroll.child(alert_sec);

    // Section 2: Top 5 Projects (borderless clickable rows)
    let mut proj_sec = div().flex().flex_col().gap_1().child(
        div()
            .px_2()
            .flex()
            .items_center()
            .justify_between()
            .pb_1()
            .child(
                div()
                    .ty_section()
                    .text_color(p.fg)
                    .child(Copy::top_projects_title(l)),
            )
            .child(
                Button::new("ov-insp-all-proj")
                    .xsmall()
                    .ghost()
                    .text_color(p.accent)
                    .label(Copy::tab_projects(l))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.select_tab(ActiveTab::Projects, cx);
                    })),
            ),
    );

    if app.snapshot.by_project.is_empty() {
        proj_sec = proj_sec.child(
            div()
                .px_2()
                .ty_cell()
                .text_color(p.fg_faint)
                .child(Copy::no_projects(l)),
        );
    } else {
        for (idx, proj) in app.snapshot.by_project.iter().take(5).enumerate() {
            let name = proj.project.as_str().to_owned();
            let active = app.filter.project.as_deref() == Some(name.as_str());
            proj_sec = proj_sec.child(
                div()
                    .id(SharedString::from(format!("insp-proj-{idx}")))
                    .cursor_pointer()
                    .px_2()
                    .py_1p5()
                    .rounded(px(5.0))
                    .bg(if active {
                        p.accent.opacity(0.14)
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .hover(|s| if active { s } else { s.bg(p.hover) })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_project_filter(name.as_str().to_owned(), cx);
                    }))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .ty_cell()
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                Icon::new(IconName::Folder)
                                    .size(px(13.0))
                                    .text_color(p.amber),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .text_color(if active { p.accent } else { p.fg })
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(proj.project.as_str().to_owned()),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .ty_meta()
                            .text_color(p.fg_muted)
                            .child(fmt_bytes(proj.bytes_saved)),
                    ),
            );
        }
    }
    scroll = scroll.child(proj_sec);

    // Section 3: Environment Specs (Argus "本机配置" open list)
    let env_sec = div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .px_2()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .ty_section()
                        .text_color(p.fg)
                        .child(Copy::env_specs_title(l)),
                )
                .child(
                    Button::new("ov-insp-tune")
                        .xsmall()
                        .ghost()
                        .text_color(p.accent)
                        .label(match l {
                            Lang::Zh => "调整费率",
                            Lang::En => "Tune rates",
                            Lang::Ja => "単価調整",
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_estimator(cx);
                        })),
                ),
        )
        .child(argus_spec_row(
            p,
            IconName::SquareTerminal,
            p.cyan,
            app.reader.file_name(),
            format!(
                "{} {} · {} / {} {}",
                fmt_int(app.snapshot.total_ledger_events),
                match l {
                    Lang::Zh => "条事件",
                    Lang::En => "events",
                    Lang::Ja => "件",
                },
                app.snapshot.by_client.len(),
                app.snapshot.idle_hosts.len(),
                Copy::chip_host(l)
            ),
        ))
        .child(argus_spec_row(
            p,
            IconName::Globe,
            p.green,
            format!(
                "Web {} / {} · Batch {} / DAG {}",
                fmt_int(t.web_hits),
                fmt_int(t.web_cached),
                fmt_int(t.batches),
                fmt_int(t.dag_batches)
            ),
            format!(
                "{} (${:.2}/M)",
                Copy::preset_name(est.preset_label, l),
                est.rate_per_m
            ),
        ));
    scroll = scroll.child(env_sec);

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
                    Icon::new(IconName::SquareTerminal)
                        .size(px(17.0))
                        .text_color(p.accent),
                )
                .child(
                    div()
                        .ty_panel_title()
                        .text_color(p.fg)
                        .child(Copy::inspector_title(l)),
                ),
        )
        .child(scroll)
}

fn host_sparklines(app: &DashboardApp, client_id: &str) -> (Vec<f64>, Vec<f64>) {
    let mut saved_bins = [0.0_f64; 12];
    let mut cmd_bins = [0.0_f64; 12];
    let evs: Vec<_> = app
        .reader
        .events()
        .iter()
        .filter(|e| e.client == client_id)
        .collect();
    if evs.is_empty() {
        return (saved_bins.to_vec(), cmd_bins.to_vec());
    }
    let chunk = (evs.len().div_ceil(12)).max(1);
    for (i, ev) in evs.iter().enumerate() {
        let bin = (i / chunk).min(11);
        saved_bins[bin] += ev.effective_raw_b.saturating_sub(ev.sent_b) as f64;
        cmd_bins[bin] += ev.jobs.max(1) as f64;
    }
    (saved_bins.to_vec(), cmd_bins.to_vec())
}

fn render_host_detail(
    app: &DashboardApp,
    c: &ClientRow,
    p: &Palette,
    l: Lang,
    cx: &mut Context<DashboardApp>,
) -> Div {
    let cid_filter = c.id.as_str().to_owned();
    let cid_traces = c.id.as_str().to_owned();
    let is_filtered = app.filter.client.as_deref() == Some(c.id.as_str());
    let seen = c
        .last_seen_ms
        .map(|ts| Copy::rel_time(ts, app.snapshot.now_ms, l))
        .unwrap_or_else(|| "—".to_owned());
    let (saved_series, cmd_series) = host_sparklines(app, &c.id);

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
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2p5()
                        .child(
                            div()
                                .w(px(28.0))
                                .h(px(28.0))
                                .rounded(px(6.0))
                                .bg(p.soft(p.cyan))
                                .border_1()
                                .border_color(p.cyan.opacity(0.28))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(Icon::new(IconName::Bot).size(px(15.0)).text_color(p.cyan)),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .ty_panel_title()
                                        .text_color(p.fg)
                                        .child(c.name.as_str().to_owned()),
                                )
                                .child(
                                    div()
                                        .ty_mono()
                                        .text_color(p.fg_faint)
                                        .child(c.id.as_str().to_owned()),
                                ),
                        ),
                )
                .child(
                    Button::new("host-insp-close")
                        .small()
                        .ghost()
                        .w(px(26.0))
                        .h(px(26.0))
                        .icon(Icon::new(IconName::Close).size(px(13.0)))
                        .text_color(p.fg_muted)
                        .tooltip("Esc")
                        .tooltip_placement(Placement::Bottom)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.selected_host = None;
                            cx.notify();
                        })),
                ),
        )
        .child(
            div()
                .id("host-insp-scroll")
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
                            fmt_bytes(c.bytes_saved),
                            p.cyan,
                            saved_series,
                        ))
                        .child(kpi_tile(
                            Copy::throughput(l),
                            fmt_int(c.commands),
                            if c.failed > 0 { p.danger } else { p.green },
                            cmd_series,
                        )),
                )
                .child(
                    div()
                        .ty_meta()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(p.fg_muted)
                        .child(Copy::host_details_title(l)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(kv_row(p, "ID", c.id.as_str().to_owned(), ValueStyle::Mono))
                        .child(kv_row(
                            p,
                            match l {
                                Lang::Zh => "默认费率",
                                Lang::En => "Preset",
                                Lang::Ja => "既定単価",
                            },
                            c.preset_id.unwrap_or(Copy::default_preset(l)).to_owned(),
                            ValueStyle::Sans,
                        ))
                        .child(kv_row(
                            p,
                            Copy::turns_avoided(l),
                            fmt_int(c.turns_avoided),
                            ValueStyle::Sans,
                        ))
                        .child(kv_row(
                            p,
                            match l {
                                Lang::Zh => "网页裁剪",
                                Lang::En => "Web trimmed",
                                Lang::Ja => "Web 削減",
                            },
                            fmt_bytes(c.web_trimmed_b),
                            ValueStyle::Sans,
                        ))
                        .child(kv_row(
                            p,
                            match l {
                                Lang::Zh => "终端裁剪",
                                Lang::En => "Shell trimmed",
                                Lang::Ja => "シェル削減",
                            },
                            fmt_bytes(c.shell_trimmed_b),
                            ValueStyle::Sans,
                        ))
                        .child(kv_row(
                            p,
                            Copy::col_latency(l),
                            fmt_ms(c.avg_ms),
                            ValueStyle::Sans,
                        ))
                        .child(kv_row(
                            p,
                            match l {
                                Lang::Zh => "失败次数",
                                Lang::En => "Failures",
                                Lang::Ja => "失敗数",
                            },
                            fmt_int(c.failed),
                            ValueStyle::Sans,
                        ))
                        .child(kv_row(p, Copy::col_time(l), seen, ValueStyle::Sans)),
                ),
        )
        .child(
            div()
                .px_4()
                .py_3()
                .flex()
                .gap_2p5()
                .child(
                    Button::new("host-insp-filter")
                        .flex_1()
                        .h(px(32.0))
                        .primary()
                        .label(if is_filtered {
                            Copy::clear_filter_btn(l).to_owned()
                        } else {
                            Copy::filter_by(l, Copy::chip_host(l), &c.name)
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_client_filter(cid_filter.as_str().to_owned(), cx);
                        })),
                )
                .child(
                    Button::new("host-insp-traces")
                        .flex_1()
                        .h(px(32.0))
                        .secondary()
                        .label(Copy::view_traces_btn(l))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.filter.client = Some(cid_traces.as_str().to_owned());
                            this.trace_sig = None;
                            this.selected_trace = None;
                            this.set_active_tab(ActiveTab::Diagnostics);
                            this.recompute(cx);
                        })),
                ),
        )
}

/// Overview right panel: Selected Host Detail or Argus open Hotspots & Env.
pub fn render_overview_inspector(app: &DashboardApp, cx: &mut Context<DashboardApp>) -> Div {
    let p = palette(app.theme);
    let l = app.lang;
    let selected = app
        .selected_host
        .as_deref()
        .and_then(|id| app.snapshot.by_client.iter().find(|c| c.id == id));

    match selected {
        Some(host) => render_host_detail(app, host, &p, l, cx),
        None => render_hotspots_and_env(app, &p, l, cx),
    }
}
