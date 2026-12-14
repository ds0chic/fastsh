use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use gpui_kit::base::motion::transition;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, ElementExt as _, GlobalState, Icon, IconName, Placement, Sizable as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, App, Bounds, Context, Div, FontWeight, Hsla, Image,
    ImageFormat, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, Pixels,
    Stateful, StatefulInteractiveElement as _, Styled, Window, WindowControlArea, div, img, px,
    relative,
};

use crate::app::{ActiveTab, DashboardApp, LiveState};
use crate::format::{fmt_int, fmt_ms};
use crate::i18n::{Copy, Lang};
use crate::telemetry::TimeWindow;
use crate::theme::{
    FONT_SANS, Palette, ThemeVariant, TypographyExt as _, palette, space, transition_slow,
};
pub use crate::views::filter_bar::render_filter_bar;

const CAPTION_BTN_W: f32 = 46.0;
const CAPTION_BTN_H: f32 = 32.0;
const NAV_PILL_W: f32 = 16.0;
const NAV_PILL_H: f32 = 3.0;

#[derive(Default)]
struct NavTabBounds {
    origin_x: Pixels,
    tabs: [Bounds<Pixels>; 4],
    placed_x: Pixels,
}

fn brand_icon() -> Arc<Image> {
    static ICON: OnceLock<Arc<Image>> = OnceLock::new();
    ICON.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../../assets/app-icon.png").to_vec(),
        ))
    })
    .clone()
}

/// Argus 1:1 48px frameless title bar with 24px brand mark and native 46x32 caption buttons.
pub fn render_title_bar(app: &DashboardApp, window: &Window, cx: &App) -> Stateful<Div> {
    let p = palette(app.theme);
    let theme = cx.theme();
    let ink = theme.foreground;
    let plain = (
        theme.secondary_hover,
        theme.secondary_active,
        theme.secondary_foreground,
    );
    let close = (theme.danger, theme.danger_active, theme.danger_foreground);

    let caption_btn = |id: &'static str,
                       area: WindowControlArea,
                       glyph: IconName,
                       (hover_bg, press_bg, hover_ink): (Hsla, Hsla, Hsla)| {
        div()
            .id(id)
            .relative()
            .flex_shrink_0()
            .w(px(CAPTION_BTN_W))
            .h(px(CAPTION_BTN_H))
            .flex()
            .items_center()
            .justify_center()
            .text_color(ink)
            .hover(move |s| s.bg(hover_bg).text_color(hover_ink))
            .active(move |s| s.bg(press_bg).text_color(hover_ink))
            .window_control_area(area)
            .child(Icon::new(glyph).small())
    };

    let maximize_glyph = if window.is_maximized() {
        IconName::WindowRestore
    } else {
        IconName::WindowMaximize
    };

    div()
        .id("title-bar")
        .w_full()
        .h(px(space::TITLE_BAR_H))
        .bg(p.bg)
        .flex_shrink_0()
        .flex()
        .flex_row()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            GlobalState::suppress_text_selection(cx);
        })
        .child(
            div()
                .h_full()
                .flex_1()
                .min_w_0()
                .window_control_area(WindowControlArea::Drag)
                .overflow_hidden()
                .flex()
                .items_center()
                .pl(px(12.0))
                .pr(px(4.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .pl(px(4.0))
                        .child(img(brand_icon()).size(px(24.0)).rounded(px(6.0)))
                        .child(
                            div()
                                .font_family(FONT_SANS)
                                .text_size(px(14.0))
                                .text_color(p.fg)
                                .child("fastsh"),
                        ),
                ),
        )
        .child(
            div()
                .h_full()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex()
                        .h(px(CAPTION_BTN_H))
                        .child(caption_btn(
                            "minimize",
                            WindowControlArea::Min,
                            IconName::WindowMinimize,
                            plain,
                        ))
                        .child(caption_btn(
                            "maximize",
                            WindowControlArea::Max,
                            maximize_glyph,
                            plain,
                        ))
                        .child(caption_btn(
                            "close",
                            WindowControlArea::Close,
                            IconName::WindowClose,
                            close,
                        )),
                )
                .child(
                    div()
                        .w_full()
                        .flex_1()
                        .window_control_area(WindowControlArea::Drag),
                ),
        )
}

fn ghost_tool_btn(
    p: &Palette,
    id: &'static str,
    icon: IconName,
    active: Option<Hsla>,
    tip: &'static str,
    on_click: impl Fn(&mut DashboardApp, &mut gpui_kit::Window, &mut Context<DashboardApp>) + 'static,
    cx: &mut Context<DashboardApp>,
) -> AnyElement {
    let btn = Button::new(id)
        .small()
        .ghost()
        .w(px(28.0))
        .h(px(28.0))
        .icon(Icon::new(icon).size(px(14.0)))
        .tooltip(tip)
        .tooltip_placement(Placement::Bottom)
        .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)));

    match active {
        Some(col) => btn
            .bg(col.opacity(0.16))
            .border_1()
            .border_color(col.opacity(0.40))
            .text_color(col)
            .into_any_element(),
        None => btn.text_color(p.fg_muted).into_any_element(),
    }
}

/// Argus-style borderless navigation bar with a centered spring-gliding short pill indicator.
pub fn render_nav_bar(
    app: &DashboardApp,
    window: &mut Window,
    cx: &mut Context<DashboardApp>,
) -> Div {
    let p = palette(app.theme);
    let l = app.lang;
    let proj_n = app.snapshot.by_project.len();
    let alerts_n = app.snapshot.alerts.len();

    let win_ix = match app.filter.window {
        TimeWindow::H24 => 0,
        TimeWindow::D7 => 1,
        TimeWindow::All => 2,
    };

    let win_switcher = TabBar::new("nav-window")
        .segmented()
        .xsmall()
        .w(px(168.0))
        .flex_shrink_0()
        .when(app.filter.drill_date.is_none(), |tb| {
            tb.selected_index(win_ix)
        })
        .on_click(cx.listener(|this, ix: &usize, _, cx| {
            let win = match *ix {
                0 => TimeWindow::H24,
                1 => TimeWindow::D7,
                _ => TimeWindow::All,
            };
            this.set_window(win, cx);
        }))
        .child(
            Tab::new()
                .flex_1()
                .label(Copy::window_label(TimeWindow::H24, l)),
        )
        .child(
            Tab::new()
                .flex_1()
                .label(Copy::window_label(TimeWindow::D7, l)),
        )
        .child(
            Tab::new()
                .flex_1()
                .label(Copy::window_label(TimeWindow::All, l)),
        );

    let (tip_insp, tip_est, tip_copy, tip_lang, tip_theme) = match l {
        Lang::Zh => (
            "切换右侧检查器 (I)",
            "费率估算器 (E)",
            "复制 Markdown 摘要",
            "切换语言 (L)",
            "切换深浅主题 (T)",
        ),
        Lang::En => (
            "Toggle Inspector (I)",
            "Cost Estimator (E)",
            "Copy Markdown Summary",
            "Switch Language (L)",
            "Toggle Theme (T)",
        ),
        Lang::Ja => (
            "インスペクター切替 (I)",
            "単価見積り (E)",
            "Markdown サマリーをコピー",
            "言語切替 (L)",
            "テーマ切替 (T)",
        ),
    };

    let right_toolbar = div()
        .flex()
        .items_center()
        .gap_1p5()
        .child(win_switcher)
        .child(div().w(px(1.0)).h(px(16.0)).mx_1p5().bg(p.stroke))
        .when(
            matches!(app.active_tab, ActiveTab::Overview | ActiveTab::Diagnostics),
            |el| {
                el.child(ghost_tool_btn(
                    &p,
                    "btn-inspector",
                    IconName::PanelRight,
                    app.show_inspector.then_some(p.accent),
                    tip_insp,
                    |this, _, cx| this.toggle_inspector(cx),
                    cx,
                ))
            },
        )
        .child(ghost_tool_btn(
            &p,
            "btn-estimator",
            IconName::Settings2,
            app.show_estimator.then_some(p.purple),
            tip_est,
            |this, _, cx| this.toggle_estimator(cx),
            cx,
        ))
        .child(ghost_tool_btn(
            &p,
            "btn-copy-md",
            if app.copied_feedback {
                IconName::Check
            } else {
                IconName::Copy
            },
            app.copied_feedback.then_some(p.green),
            tip_copy,
            |this, window, cx| this.copy_markdown(window, cx),
            cx,
        ))
        .child(
            Button::new("btn-lang")
                .small()
                .ghost()
                .px_2()
                .text_color(p.fg_muted)
                .icon(Icon::new(IconName::Globe).size(px(13.0)))
                .label(l.code())
                .tooltip(tip_lang)
                .tooltip_placement(Placement::Bottom)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.cycle_lang(window, cx);
                })),
        )
        .child(ghost_tool_btn(
            &p,
            "btn-theme",
            match app.theme {
                ThemeVariant::Dark => IconName::Sun,
                ThemeVariant::Light => IconName::Moon,
            },
            None,
            tip_theme,
            |this, _, cx| this.toggle_theme(cx),
            cx,
        ));

    let diag_label = if alerts_n > 0 {
        format!("{} ({alerts_n})", Copy::tab_diagnostics(l))
    } else {
        Copy::tab_diagnostics(l).to_owned()
    };

    let active_ix = app.active_tab as usize;
    let bounds_rc: Rc<RefCell<NavTabBounds>> = window
        .use_keyed_state("argus-nav-bounds", cx, |_, _| {
            Rc::new(RefCell::new(NavTabBounds::default()))
        })
        .read(cx)
        .clone();

    let (target_x, has_measured) = {
        let mut b = bounds_rc.borrow_mut();
        let tab_b = b.tabs[active_ix];
        if tab_b.size.width > px(0.0) {
            let x = (tab_b.origin.x - b.origin_x) + (tab_b.size.width - px(NAV_PILL_W)) * 0.5;
            b.placed_x = x;
            (x, true)
        } else {
            (px(0.0), false)
        }
    };

    let pill_x = transition(
        "argus-nav-pill-x",
        target_x,
        transition_slow(cx),
        window,
        cx,
    );

    let view = window.current_view();
    let tab_specs: [(ActiveTab, String, bool); 4] = [
        (ActiveTab::Overview, Copy::tab_overview(l).to_owned(), false),
        (
            ActiveTab::Performance,
            Copy::tab_performance(l).to_owned(),
            false,
        ),
        (
            ActiveTab::Projects,
            format!("{} ({proj_n})", Copy::tab_projects(l)),
            false,
        ),
        (ActiveTab::Diagnostics, diag_label, alerts_n > 0),
    ];

    let bounds_strip = bounds_rc.clone();
    let mut tab_strip = div()
        .relative()
        .flex()
        .items_center()
        .gap(px(2.0))
        .on_prepaint(move |bounds, _, _| {
            bounds_strip.borrow_mut().origin_x = bounds.origin.x;
        });

    for (ix, (tab_kind, label, show_dot)) in tab_specs.into_iter().enumerate() {
        let selected = active_ix == ix;
        let bounds_tab = bounds_rc.clone();
        let tab_item = div()
            .id(gpui_kit::SharedString::from(format!("argus-nav-tab-{ix}")))
            .h(px(32.0))
            .px(px(12.0))
            .rounded(px(4.0))
            .cursor_pointer()
            .flex()
            .items_center()
            .gap_1p5()
            .font_family(FONT_SANS)
            .text_size(px(13.0))
            .line_height(relative(1.4))
            .text_color(if selected { p.fg } else { p.fg_muted })
            .hover(|s| s.bg(p.hover).text_color(p.fg))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.select_tab(tab_kind, cx);
            }))
            .on_prepaint(move |bounds, window, _| {
                let mut m = bounds_tab.borrow_mut();
                m.tabs[ix] = bounds;
                if ix == active_ix && bounds.size.width > px(0.0) {
                    let next_x =
                        (bounds.origin.x - m.origin_x) + (bounds.size.width - px(NAV_PILL_W)) * 0.5;
                    if (next_x - m.placed_x).abs() > px(0.5) {
                        window.on_next_frame(move |_, cx| cx.notify(view));
                    }
                }
            })
            .child(
                div()
                    .relative()
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .invisible()
                            .child(label.clone()),
                    )
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(selected, |d| d.font_weight(FontWeight::MEDIUM))
                            .child(label),
                    ),
            )
            .when(show_dot, |el| {
                el.child(div().w(px(6.0)).h(px(6.0)).rounded(px(99.0)).bg(p.danger))
            });
        tab_strip = tab_strip.child(tab_item);
    }

    if has_measured {
        tab_strip = tab_strip.child(
            div()
                .absolute()
                .bottom(px(2.0))
                .left(pill_x)
                .w(px(NAV_PILL_W))
                .h(px(NAV_PILL_H))
                .rounded(px(2.0))
                .bg(p.accent),
        );
    }

    div()
        .w_full()
        .px(px(space::PAGE_X))
        .pb(px(6.0))
        .bg(p.bg)
        .flex()
        .items_center()
        .child(tab_strip)
        .child(
            div()
                .flex_1()
                .min_w(px(16.0))
                .h(px(32.0))
                .window_control_area(WindowControlArea::Drag),
        )
        .child(right_toolbar)
}

fn status_kv(p: &Palette, label: &str, value: String) -> Div {
    div()
        .flex()
        .items_center()
        .gap_1()
        .ty_meta()
        .child(div().text_color(p.fg_faint).child(label.to_owned()))
        .child(div().text_color(p.fg_muted).child(value))
}

/// Argus-style 30px bottom status bar with calm monochrome stats & two rounded control capsules.
pub fn render_status_bar(app: &DashboardApp, cx: &mut Context<DashboardApp>) -> Div {
    let p = palette(app.theme);
    let l = app.lang;
    let t = &app.snapshot.totals;
    let is_live = app.live_state == LiveState::Live;
    let alerts_n = app.snapshot.alerts.len();

    let dot = div()
        .w(px(6.0))
        .h(px(6.0))
        .rounded(px(99.0))
        .bg(if is_live { p.green } else { p.amber });
    let live_dot = if is_live {
        dot.with_animation(
            "status-pulse",
            Animation::new(Duration::from_millis(1800)).repeat(),
            |el, delta| {
                let wave = (delta * std::f32::consts::TAU).sin() * 0.5 + 0.5;
                el.opacity(0.45 + 0.55 * wave)
            },
        )
        .into_any_element()
    } else {
        dot.into_any_element()
    };

    let (tip_live, tip_refresh, tip_health) = match l {
        Lang::Zh => (
            "暂停/恢复实时监听 (P)",
            "立即重新加载账本 (R)",
            "查看告警与执行记录",
        ),
        Lang::En => (
            "Pause/Resume Live Tail (P)",
            "Reload Ledger Now (R)",
            "Open Diagnostics & Alerts",
        ),
        Lang::Ja => (
            "ライブ監視の一時停止/再開 (P)",
            "台帳を再読み込み (R)",
            "診断とアラートを開く",
        ),
    };

    let live_capsule = div()
        .h(px(22.0))
        .px_2()
        .rounded(px(99.0))
        .bg(p.control)
        .border_1()
        .border_color(p.stroke)
        .flex()
        .items_center()
        .gap_1()
        .child(
            Button::new("status-live-toggle")
                .xsmall()
                .ghost()
                .px_1()
                .ty_meta()
                .text_color(if is_live { p.fg_muted } else { p.amber })
                .tooltip(tip_live)
                .tooltip_placement(Placement::Top)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_live(cx);
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(live_dot)
                        .child(if is_live {
                            format!("{} · 1.5s", Copy::live(l))
                        } else {
                            Copy::paused(l).to_owned()
                        })
                        .child(
                            Icon::new(if is_live {
                                IconName::Pause
                            } else {
                                IconName::Play
                            })
                            .size(px(10.0)),
                        ),
                ),
        )
        .child(div().w(px(1.0)).h(px(10.0)).bg(p.stroke))
        .child(
            Button::new("status-refresh")
                .xsmall()
                .ghost()
                .w(px(18.0))
                .h(px(18.0))
                .icon(Icon::new(IconName::RefreshCw).size(px(11.0)))
                .text_color(p.fg_muted)
                .tooltip(tip_refresh)
                .tooltip_placement(Placement::Top)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.force_refresh(cx);
                })),
        );

    let health_capsule = Button::new("status-health-btn")
        .xsmall()
        .ghost()
        .h(px(22.0))
        .px_2p5()
        .rounded(px(99.0))
        .bg(if alerts_n > 0 {
            p.soft(p.danger)
        } else {
            p.control
        })
        .border_1()
        .border_color(if alerts_n > 0 {
            p.danger.opacity(0.32)
        } else {
            p.stroke
        })
        .ty_meta()
        .text_color(if alerts_n > 0 { p.danger } else { p.fg_muted })
        .tooltip(tip_health)
        .tooltip_placement(Placement::Top)
        .on_click(cx.listener(|this, _, _, cx| {
            this.select_tab(ActiveTab::Diagnostics, cx);
        }))
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    Icon::new(if alerts_n > 0 {
                        IconName::TriangleAlert
                    } else {
                        IconName::CircleCheck
                    })
                    .size(px(11.0))
                    .text_color(if alerts_n > 0 { p.danger } else { p.green }),
                )
                .child(if alerts_n > 0 {
                    format!("{alerts_n} {}", Copy::tab_alerts(l))
                } else {
                    Copy::healthy_ok(l).to_owned()
                }),
        );

    div()
        .w_full()
        .pt(px(6.0))
        .pb(px(8.0))
        .px(px(16.0))
        .bg(p.bg)
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(20.0))
                .child(div().ty_meta().text_color(p.fg_faint).child("fastsh"))
                .child(status_kv(
                    &p,
                    Copy::chip_host(l),
                    fmt_int(app.snapshot.by_client.len() as u64),
                ))
                .child(status_kv(
                    &p,
                    match l {
                        Lang::Zh => "事件",
                        Lang::En => "Events",
                        Lang::Ja => "イベント",
                    },
                    fmt_int(app.snapshot.total_ledger_events),
                ))
                .child(status_kv(
                    &p,
                    Copy::native_pct(l),
                    format!("{:.1}%", t.builtin_pct),
                ))
                .child(status_kv(
                    &p,
                    Copy::latency(l),
                    format!("{} / {}", fmt_ms(t.median_ms), fmt_ms(t.p95_ms)),
                ))
                .child(status_kv(
                    &p,
                    Copy::compression(l),
                    format!("{:.1}x", t.compression_ratio),
                )),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(live_capsule)
                .child(health_capsule),
        )
}
