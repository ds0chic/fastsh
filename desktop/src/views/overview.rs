use gpui_kit::base::motion::spring;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::collapsible::Collapsible;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, IconName};
use gpui_kit::{
    Context, Div, InteractiveElement as _, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled, Window, div, px,
};

use crate::app::DashboardApp;
use crate::format::{fmt_bytes, fmt_int, fmt_ms};
use crate::i18n::{Copy, Lang};
use crate::theme::{Palette, TypographyExt as _, palette, space};
use crate::views::{inspector, pill_badge, surface_card, vitals};

fn host_col_header(p: &Palette, width: f32, top: String, bottom: &str) -> Div {
    div()
        .w(px(width))
        .px_2p5()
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
                .child(bottom.to_owned()),
        )
}

/// Overview page: Unified Vitals ribbon + Argus Hosts table + spring-animated Right Inspector.
pub fn render_overview_view(
    app: &DashboardApp,
    window: &mut Window,
    cx: &mut Context<DashboardApp>,
) -> Div {
    let p = palette(app.theme);
    let l = app.lang;
    let t = &app.snapshot.totals;
    let clients = &app.snapshot.by_client;
    let max_saved = clients
        .iter()
        .map(|c| c.bytes_saved)
        .max()
        .unwrap_or(1)
        .max(1);
    let max_failed = clients.iter().map(|c| c.failed).max().unwrap_or(1).max(1);

    let mut rows = div()
        .id("overview-hosts-scroll")
        .flex_1()
        .min_h_0()
        .overflow_y_scrollbar()
        .flex()
        .flex_col()
        .py_1();

    if app.snapshot.total_ledger_events == 0 {
        rows = rows.child(
            div()
                .flex_1()
                .py_10()
                .px_6()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .child(
                    Icon::new(IconName::SquareTerminal)
                        .size(px(28.0))
                        .text_color(p.accent),
                )
                .child(
                    div()
                        .ty_section()
                        .text_color(p.fg)
                        .child(Copy::empty_ledger_title(l)),
                )
                .child(
                    div()
                        .ty_body()
                        .text_color(p.fg_muted)
                        .child(Copy::empty_ledger_desc(l)),
                )
                .child(
                    div()
                        .px_3()
                        .py_1p5()
                        .rounded(px(6.0))
                        .bg(p.layer_strong)
                        .border_1()
                        .border_color(p.stroke)
                        .ty_mono()
                        .text_color(p.fg_muted)
                        .child(app.reader.path().display().to_string()),
                )
                .child(
                    Button::new("empty-refresh-btn")
                        .small()
                        .primary()
                        .label(Copy::refresh_now(l))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.force_refresh(cx);
                        })),
                ),
        );
    } else if clients.is_empty() {
        rows = rows.child(
            div()
                .py_8()
                .flex()
                .items_center()
                .justify_center()
                .ty_body()
                .text_color(p.fg_muted)
                .child(Copy::no_hosts(l)),
        );
    } else {
        for (idx, c) in clients.iter().enumerate() {
            let cid = c.id.as_str().to_owned();
            let selected = app.selected_host.as_deref() == Some(cid.as_str());
            let filtered = app.filter.client.as_deref() == Some(cid.as_str());
            let saved_ratio = c.bytes_saved as f32 / max_saved as f32;
            let fail_ratio = c.failed as f32 / max_failed as f32;
            let seen = c
                .last_seen_ms
                .map(|ts| Copy::rel_time(ts, app.snapshot.now_ms, l))
                .unwrap_or_else(|| "—".to_owned());

            let mut name_row = div()
                .flex()
                .items_center()
                .gap_2()
                .min_w_0()
                .child(Icon::new(IconName::Bot).size(px(14.0)).text_color(p.cyan))
                .child(
                    div()
                        .ty_body()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(p.fg)
                        .whitespace_nowrap()
                        .child(c.name.as_str().to_owned()),
                )
                .child(
                    div()
                        .ty_mono()
                        .text_color(p.fg_faint)
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(c.id.as_str().to_owned()),
                );

            if filtered {
                name_row = name_row.child(pill_badge(
                    Copy::filtered_badge(l),
                    p.accent,
                    p.soft(p.accent),
                    p.accent.opacity(0.35),
                ));
            }

            rows = rows.child(
                div()
                    .id(SharedString::from(format!("ov-host-row-{idx}")))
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
                        let target = cid.as_str().to_owned();
                        if this.selected_host.as_deref() == Some(target.as_str()) {
                            this.selected_host = None;
                        } else {
                            this.selected_host = Some(target);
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
                    .child(div().flex_1().min_w_0().pr_3().child(name_row))
                    .child(
                        div()
                            .w(px(86.0))
                            .flex_shrink_0()
                            .px_2p5()
                            .flex()
                            .justify_end()
                            .ty_cell()
                            .text_color(if c.commands > 0 {
                                p.fg.opacity(0.88)
                            } else {
                                p.fg_faint
                            })
                            .child(fmt_int(c.commands)),
                    )
                    .child(
                        div()
                            .w(px(86.0))
                            .flex_shrink_0()
                            .px_2p5()
                            .flex()
                            .justify_end()
                            .ty_cell()
                            .text_color(if c.turns_avoided > 0 {
                                p.fg.opacity(0.88)
                            } else {
                                p.fg_faint
                            })
                            .child(fmt_int(c.turns_avoided)),
                    )
                    .child(
                        div()
                            .w(px(96.0))
                            .h_full()
                            .flex_shrink_0()
                            .px_2p5()
                            .bg(p.heat(saved_ratio))
                            .flex()
                            .items_center()
                            .justify_end()
                            .ty_cell()
                            .font_weight(if c.bytes_saved > 0 {
                                gpui_kit::FontWeight::MEDIUM
                            } else {
                                gpui_kit::FontWeight::NORMAL
                            })
                            .text_color(if c.bytes_saved > 0 { p.fg } else { p.fg_faint })
                            .child(fmt_bytes(c.bytes_saved)),
                    )
                    .child(
                        div()
                            .w(px(78.0))
                            .flex_shrink_0()
                            .px_2p5()
                            .flex()
                            .justify_end()
                            .ty_cell()
                            .text_color(p.fg.opacity(0.88))
                            .child(fmt_ms(c.avg_ms)),
                    )
                    .child(
                        div()
                            .w(px(72.0))
                            .h_full()
                            .flex_shrink_0()
                            .px_2p5()
                            .bg(p.danger_heat(fail_ratio))
                            .flex()
                            .items_center()
                            .justify_end()
                            .ty_cell()
                            .text_color(if c.failed > 0 { p.danger } else { p.fg_faint })
                            .child(fmt_int(c.failed)),
                    )
                    .child(
                        div()
                            .w(px(84.0))
                            .flex_shrink_0()
                            .px_2p5()
                            .flex()
                            .justify_end()
                            .ty_cell()
                            .text_color(p.fg_faint)
                            .child(seen),
                    ),
            );
        }
    }

    if !app.snapshot.idle_hosts.is_empty() {
        let count = app.snapshot.idle_hosts.len();
        let mut chips = div().px_4().pb_3().pt_1p5().flex().flex_wrap().gap_2();
        for h in &app.snapshot.idle_hosts {
            chips = chips.child(pill_badge(
                h.name.as_str().to_owned(),
                p.fg_muted,
                p.layer_strong,
                p.stroke,
            ));
        }
        let toggle = div()
            .id("idle-hosts-toggle")
            .cursor_pointer()
            .px_4()
            .py_2p5()
            .bg(p.layer_strong.opacity(0.55))
            .hover(|s| s.bg(p.hover))
            .flex()
            .items_center()
            .gap_1p5()
            .ty_cell()
            .font_weight(gpui_kit::FontWeight::MEDIUM)
            .text_color(p.fg_muted)
            .on_click(cx.listener(|this, _, _, cx| {
                this.idle_hosts_expanded = !this.idle_hosts_expanded;
                cx.notify();
            }))
            .child(
                Icon::new(if app.idle_hosts_expanded {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .size(px(13.0)),
            )
            .child(format!("{} ({count})", Copy::idle_hosts(l)));

        rows = rows.child(
            div()
                .mt_2()
                .flex_shrink_0()
                .border_t_1()
                .border_color(p.stroke)
                .child(
                    Collapsible::new()
                        .open(app.idle_hosts_expanded)
                        .motion_id("idle-hosts-collapsible")
                        .child(toggle)
                        .content(chips),
                ),
        );
    }

    let hosts_card = surface_card(p.layer, p.stroke)
        .flex_1()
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
                .items_end()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(div().ty_section().text_color(p.fg).child(format!(
                            "{} {}",
                            clients.len(),
                            match l {
                                Lang::Zh => "个活跃宿主",
                                Lang::En => "Active Hosts",
                                Lang::Ja => "アクティブホスト",
                            }
                        )))
                        .child(
                            div()
                                .ty_table_hdr()
                                .text_color(p.fg_muted)
                                .child(Copy::chip_host(l)),
                        ),
                )
                .child(host_col_header(
                    &p,
                    86.0,
                    fmt_int(t.commands),
                    Copy::throughput(l),
                ))
                .child(host_col_header(
                    &p,
                    86.0,
                    fmt_int(t.turns_avoided),
                    Copy::turns_avoided(l),
                ))
                .child(host_col_header(
                    &p,
                    96.0,
                    fmt_bytes(t.bytes_saved),
                    Copy::col_saved(l),
                ))
                .child(host_col_header(
                    &p,
                    78.0,
                    fmt_ms(t.median_ms),
                    Copy::col_latency(l),
                ))
                .child(host_col_header(
                    &p,
                    72.0,
                    fmt_int(t.failed_jobs),
                    match l {
                        Lang::Zh => "失败",
                        Lang::En => "Failed",
                        Lang::Ja => "失敗",
                    },
                ))
                .child(
                    div()
                        .w(px(84.0))
                        .px_2p5()
                        .flex_shrink_0()
                        .flex()
                        .justify_end()
                        .ty_table_hdr()
                        .text_color(p.fg_muted)
                        .whitespace_nowrap()
                        .child(Copy::col_time(l)),
                ),
        )
        .child(rows);

    let left_pane = div()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .flex()
        .flex_col()
        .child(hosts_card);

    let reveal: f32 = spring(
        "overview-inspector-reveal",
        if app.show_inspector { 1.0_f32 } else { 0.0_f32 },
        cx.theme().motion_tokens().spring_control,
        window,
        cx,
    );

    let mut split = div().flex_1().min_h_0().flex().child(left_pane);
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
                .child(inspector::render_overview_inspector(app, cx)),
        );
    }

    div()
        .size_full()
        .px(px(space::PAGE_X))
        .flex()
        .flex_col()
        .gap(px(space::PANEL_GAP))
        .min_h_0()
        .child(vitals::render_vitals_band(app, cx))
        .child(split)
}
