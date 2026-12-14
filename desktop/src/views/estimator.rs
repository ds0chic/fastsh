use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::{Context, Div, ParentElement as _, SharedString, Styled, div, px};

use crate::app::DashboardApp;
use crate::i18n::Copy;
use crate::telemetry::{PresetChoice, SavingsParams};
use crate::theme::{TypographyExt as _, palette, space};

/// Sleek Fluent parameter drawer animated via `Collapsible::motion_id`.
pub fn render_estimator_drawer(app: &DashboardApp, cx: &mut Context<DashboardApp>) -> Div {
    let p = palette(app.theme);
    let l = app.lang;
    let params = &app.savings_params;

    let preset_ix = match params.preset {
        PresetChoice::AutoBlend => 0,
        PresetChoice::Gemini => 1,
        PresetChoice::Claude => 2,
        PresetChoice::ChatGpt => 3,
        PresetChoice::Custom => 4,
    };

    let preset_bar = TabBar::new("est-presets")
        .segmented()
        .xsmall()
        .w(px(410.0))
        .flex_shrink_0()
        .selected_index(preset_ix)
        .on_click(cx.listener(|this, ix: &usize, _, cx| {
            let choice = match *ix {
                0 => PresetChoice::AutoBlend,
                1 => PresetChoice::Gemini,
                2 => PresetChoice::Claude,
                3 => PresetChoice::ChatGpt,
                _ => PresetChoice::Custom,
            };
            this.update_savings_params(|s| s.preset = choice, cx);
        }))
        .child(Tab::new().flex_1().label(Copy::preset_auto(l)))
        .child(Tab::new().flex_1().label("Gemini $1.25"))
        .child(Tab::new().flex_1().label("Claude $3.00"))
        .child(Tab::new().flex_1().label("ChatGPT $2.50"))
        .child(Tab::new().flex_1().label(Copy::preset_custom(l)));

    let stepper = |id: &'static str,
                   title: &'static str,
                   val: String,
                   on_dec: fn(&mut SavingsParams),
                   on_inc: fn(&mut SavingsParams)| {
        div()
            .px_2p5()
            .py_1()
            .rounded(px(6.0))
            .bg(p.layer)
            .border_1()
            .border_color(p.stroke)
            .flex()
            .items_center()
            .gap_2()
            .child(div().ty_meta().text_color(p.fg_muted).child(title))
            .child(
                Button::new(SharedString::from(format!("{id}-dec")))
                    .xsmall()
                    .ghost()
                    .label("−")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.update_savings_params(on_dec, cx);
                    })),
            )
            .child(
                div()
                    .ty_cell()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(p.fg)
                    .child(val),
            )
            .child(
                Button::new(SharedString::from(format!("{id}-inc")))
                    .xsmall()
                    .ghost()
                    .label("+")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.update_savings_params(on_inc, cx);
                    })),
            )
    };

    div()
        .w_full()
        .px(px(space::PAGE_X))
        .py_3()
        .bg(p.layer_strong)
        .border_b_1()
        .border_color(p.stroke)
        .flex()
        .flex_col()
        .gap_2p5()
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
                        .child(
                            div()
                                .ty_section()
                                .text_color(p.fg)
                                .child(Copy::estimator_title(l)),
                        )
                        .child(preset_bar),
                )
                .child(
                    Button::new("est-reset")
                        .xsmall()
                        .ghost()
                        .label(Copy::reset_default(l))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.reset_savings_params(cx);
                        })),
                ),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(stepper(
                    "rate",
                    Copy::step_rate(l),
                    format!("${:.2}", params.custom_rate_per_m),
                    |s| {
                        s.preset = PresetChoice::Custom;
                        s.custom_rate_per_m = (s.custom_rate_per_m - 0.25).max(0.25);
                    },
                    |s| {
                        s.preset = PresetChoice::Custom;
                        s.custom_rate_per_m = (s.custom_rate_per_m + 0.25).min(30.0);
                    },
                ))
                .child(stepper(
                    "turn_k",
                    Copy::step_turn_k(l),
                    format!("{:.1}k", params.turn_k_tokens),
                    |s| s.turn_k_tokens = (s.turn_k_tokens - 0.5).max(0.5),
                    |s| s.turn_k_tokens = (s.turn_k_tokens + 0.5).min(12.0),
                ))
                .child(stepper(
                    "turn_s",
                    Copy::step_turn_s(l),
                    format!("{:.1}s", params.turn_s),
                    |s| s.turn_s = (s.turn_s - 0.5).max(0.5),
                    |s| s.turn_s = (s.turn_s + 0.5).min(15.0),
                ))
                .child(stepper(
                    "shell_bpt",
                    Copy::step_shell_bpt(l),
                    format!("{:.1}", params.shell_bytes_per_token),
                    |s| s.shell_bytes_per_token = (s.shell_bytes_per_token - 0.1).max(1.5),
                    |s| s.shell_bytes_per_token = (s.shell_bytes_per_token + 0.1).min(8.0),
                )),
        )
}
