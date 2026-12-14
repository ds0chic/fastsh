use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, IconName};
use gpui_kit::{
    Context, Div, InteractiveElement as _, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled, div, px,
};

use crate::app::DashboardApp;
use crate::format::{fmt_bytes, fmt_int, fmt_ms};
use crate::i18n::{Copy, Lang};
use crate::theme::{Palette, TypographyExt as _, palette, space};
use crate::views::surface_card;
use crate::views::table_sort::{ProjectSortCol, sort_projects};

fn sort_hdr(
    app: &DashboardApp,
    p: &Palette,
    col: ProjectSortCol,
    width: f32,
    top: String,
    bottom: &str,
    cx: &mut Context<DashboardApp>,
) -> gpui_kit::Stateful<Div> {
    let active = app.project_sort.col == col;
    let arrow = app.project_sort.indicator(col);
    let label = if arrow.is_empty() {
        bottom.to_owned()
    } else {
        format!("{bottom} {arrow}")
    };
    div()
        .id(SharedString::from(format!("proj-sort-{col:?}")))
        .w(px(width))
        .px_2p5()
        .flex_shrink_0()
        .cursor_pointer()
        .py(px(2.0))
        .rounded(px(4.0))
        .hover(|s| s.bg(p.hover))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.project_sort.toggle(col);
            cx.notify();
        }))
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
                .text_color(if active { p.accent } else { p.fg_muted })
                .whitespace_nowrap()
                .child(label),
        )
}

/// Argus-style sortable tabular Projects view with proportional heat cells and ghost trace jump.
pub fn render_projects_view(app: &DashboardApp, cx: &mut Context<DashboardApp>) -> Div {
    let p = palette(app.theme);
    let l = app.lang;
    let t = &app.snapshot.totals;
    let sorted = sort_projects(&app.snapshot.by_project, app.project_sort);
    let proj_count = sorted.len();
    let max_saved = app
        .snapshot
        .by_project
        .iter()
        .map(|r| r.bytes_saved)
        .max()
        .unwrap_or(1)
        .max(1);

    let mut rows = div()
        .id("projects-scroll")
        .flex_1()
        .min_h_0()
        .overflow_y_scrollbar()
        .flex()
        .flex_col()
        .py_1();

    if sorted.is_empty() {
        rows = rows.child(
            div()
                .py_8()
                .flex()
                .items_center()
                .justify_center()
                .ty_body()
                .text_color(p.fg_muted)
                .child(Copy::no_projects(l)),
        );
    } else {
        for (idx, proj) in sorted.into_iter().take(60).enumerate() {
            let name = proj.project.as_str().to_owned();
            let jump_name = proj.project.as_str().to_owned();
            let active = app.filter.project.as_deref() == Some(name.as_str());
            let ratio = proj.bytes_saved as f32 / max_saved as f32;
            let trim_pct = if proj.effective_raw_b > 0 {
                ((proj.bytes_saved as f64 * 100.0) / proj.effective_raw_b as f64).round() as u64
            } else {
                0
            };

            rows =
                rows.child(
                    div()
                        .id(SharedString::from(format!("proj-row-{idx}")))
                        .w_full()
                        .h(px(space::ROW_H))
                        .flex_shrink_0()
                        .cursor_pointer()
                        .bg(if active {
                            p.accent.opacity(0.14)
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .hover(|s| if active { s } else { s.bg(p.hover) })
                        .flex()
                        .items_center()
                        .pl(px(4.0))
                        .pr_4()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_project_filter(name.as_str().to_owned(), cx);
                        }))
                        .child(div().w(px(3.0)).h(px(18.0)).mr(px(9.0)).rounded(px(99.0)).bg(
                            if active {
                                p.accent
                            } else {
                                gpui_kit::transparent_black()
                            },
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .pr_3()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    Icon::new(IconName::Folder)
                                        .size(px(14.0))
                                        .text_color(p.amber),
                                )
                                .child(
                                    div()
                                        .ty_body()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.fg)
                                        .whitespace_nowrap()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .child(proj.project.as_str().to_owned()),
                                ),
                        )
                        .child(
                            div()
                                .w(px(80.0))
                                .flex_shrink_0()
                                .px_2p5()
                                .flex()
                                .justify_end()
                                .ty_cell()
                                .text_color(if trim_pct > 0 { p.green } else { p.fg_faint })
                                .child(if trim_pct > 0 {
                                    format!("-{trim_pct}%")
                                } else {
                                    "0%".to_owned()
                                }),
                        )
                        .child(
                            div()
                                .w(px(94.0))
                                .flex_shrink_0()
                                .px_2p5()
                                .flex()
                                .justify_end()
                                .ty_cell()
                                .text_color(if proj.commands > 0 {
                                    p.fg.opacity(0.88)
                                } else {
                                    p.fg_faint
                                })
                                .child(fmt_int(proj.commands)),
                        )
                        .child(
                            div()
                                .w(px(104.0))
                                .h_full()
                                .flex_shrink_0()
                                .px_2p5()
                                .bg(p.heat(ratio))
                                .flex()
                                .items_center()
                                .justify_end()
                                .ty_cell()
                                .font_weight(if proj.bytes_saved > 0 {
                                    gpui_kit::FontWeight::MEDIUM
                                } else {
                                    gpui_kit::FontWeight::NORMAL
                                })
                                .text_color(if proj.bytes_saved > 0 {
                                    p.fg
                                } else {
                                    p.fg_faint
                                })
                                .child(fmt_bytes(proj.bytes_saved)),
                        )
                        .child(
                            div()
                                .w(px(84.0))
                                .flex_shrink_0()
                                .px_2p5()
                                .flex()
                                .justify_end()
                                .ty_cell()
                                .text_color(p.fg.opacity(0.88))
                                .child(fmt_ms(proj.avg_ms)),
                        )
                        .child(
                            div()
                                .w(px(82.0))
                                .h_full()
                                .flex_shrink_0()
                                .px_2p5()
                                .bg(if proj.fail_pct < 15.0 {
                                    gpui_kit::transparent_black()
                                } else {
                                    p.danger_heat(((proj.fail_pct - 10.0) / 40.0) as f32)
                                })
                                .flex()
                                .items_center()
                                .justify_end()
                                .ty_cell()
                                .text_color(if proj.fail_pct >= 15.0 {
                                    p.danger
                                } else if proj.fail_pct > 0.0 {
                                    p.fg_muted
                                } else {
                                    p.fg_faint
                                })
                                .child(format!("{:.0}%", proj.fail_pct)),
                        )
                        .child(
                            div()
                                .w(px(92.0))
                                .flex_shrink_0()
                                .flex()
                                .justify_end()
                                .child(
                                    Button::new(SharedString::from(format!("proj-jump-{idx}")))
                                        .xsmall()
                                        .ghost()
                                        .ty_meta()
                                        .text_color(p.fg_muted)
                                        .label(Copy::view_traces_btn(l))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.jump_project_traces(
                                                jump_name.as_str().to_owned(),
                                                window,
                                                cx,
                                            );
                                        })),
                                ),
                        ),
                );
        }
    }

    let trim_overall = if t.compression_ratio > 1.0 {
        ((1.0 - 1.0 / t.compression_ratio) * 100.0).round() as u64
    } else {
        0
    };
    let total_jobs = t.builtin_jobs + t.external_jobs;
    let fail_rate = if total_jobs > 0 {
        t.failed_jobs as f64 * 100.0 / total_jobs as f64
    } else {
        0.0
    };

    let hdr_trim = sort_hdr(
        app,
        &p,
        ProjectSortCol::TrimPct,
        80.0,
        format!("-{trim_overall}%"),
        Copy::col_ratio(l),
        cx,
    );
    let hdr_cmds = sort_hdr(
        app,
        &p,
        ProjectSortCol::Commands,
        94.0,
        fmt_int(t.commands),
        Copy::throughput(l),
        cx,
    );
    let hdr_saved = sort_hdr(
        app,
        &p,
        ProjectSortCol::BytesSaved,
        104.0,
        fmt_bytes(t.bytes_saved),
        Copy::col_saved(l),
        cx,
    );
    let hdr_ms = sort_hdr(
        app,
        &p,
        ProjectSortCol::AvgMs,
        84.0,
        fmt_ms(t.median_ms),
        Copy::col_latency(l),
        cx,
    );
    let hdr_fail = sort_hdr(
        app,
        &p,
        ProjectSortCol::FailPct,
        82.0,
        format!("{fail_rate:.1}%"),
        match l {
            Lang::Zh => "失败率",
            Lang::En => "Fail %",
            Lang::Ja => "失敗率",
        },
        cx,
    );

    let table = surface_card(p.layer, p.stroke)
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
                            "{proj_count} {}",
                            match l {
                                Lang::Zh => "个项目",
                                Lang::En => "Projects",
                                Lang::Ja => "プロジェクト",
                            }
                        )))
                        .child(
                            div()
                                .ty_table_hdr()
                                .text_color(p.fg_muted)
                                .child(Copy::chip_project(l)),
                        ),
                )
                .child(hdr_trim)
                .child(hdr_cmds)
                .child(hdr_saved)
                .child(hdr_ms)
                .child(hdr_fail)
                .child(div().w(px(92.0)).flex_shrink_0()),
        )
        .child(rows);

    div()
        .size_full()
        .px(px(space::PAGE_X))
        .flex()
        .flex_col()
        .min_h_0()
        .child(table)
}
