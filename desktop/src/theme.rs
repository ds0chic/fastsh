use std::sync::{Arc, LazyLock};

use serde::{Deserialize, Serialize};

use gpui_kit::component::{Theme, ThemeMode, ThemeTokens};
use gpui_kit::{
    App, FontFeatures, FontWeight, Hsla, SharedString, Styled, px, relative, rgb, transparent_black,
};

pub const FONT_SANS: &str = "Segoe UI Variable Text";
pub const FONT_DISPLAY: &str = "Segoe UI Variable Display";
pub const FONT_MONO: &str = "Cascadia Mono";

/// Unified Argus 1:1 layout spacing constants.
pub mod space {
    pub const TITLE_BAR_H: f32 = 48.0;
    pub const PAGE_X: f32 = 12.0;
    pub const PANEL_GAP: f32 = 10.0;
    pub const PERF_GAP: f32 = 12.0;
    pub const VITALS_H: f32 = 128.0;
    pub const INSPECTOR_W: f32 = 316.0;
    pub const ROW_H: f32 = 36.0;
}

/// Argus Fluent move transition (250 ms, cubic-bezier(0.33, 0.0, 0.1, 1.0)).
pub fn transition_slow(cx: &App) -> gpui_kit::base::motion::Transition {
    let ms = if cx.reduce_motion() { 0 } else { 250 };
    gpui_kit::base::motion::Transition::new(std::time::Duration::from_millis(ms))
        .ease(gpui_kit::base::animation::cubic_bezier(0.33, 0.0, 0.1, 1.0))
}

/// Unified Argus-faithful typography scale across all views.
pub trait TypographyExt: Styled + Sized {
    fn ty_hero(self) -> Self {
        self.font_family(FONT_DISPLAY)
            .text_size(px(34.0))
            .line_height(relative(1.05))
            .font_weight(FontWeight(330.0))
    }

    fn ty_title(self) -> Self {
        self.font_family(FONT_DISPLAY)
            .text_size(px(22.0))
            .line_height(px(28.0))
            .font_weight(FontWeight::SEMIBOLD)
    }

    fn ty_kpi(self) -> Self {
        self.font_family(FONT_DISPLAY)
            .text_size(px(20.0))
            .line_height(px(26.0))
            .font_weight(FontWeight::NORMAL)
    }

    fn ty_panel_title(self) -> Self {
        self.font_family(FONT_SANS)
            .text_size(px(16.0))
            .line_height(px(22.0))
            .font_weight(FontWeight::SEMIBOLD)
    }

    fn ty_section(self) -> Self {
        self.font_family(FONT_SANS)
            .text_size(px(14.0))
            .line_height(px(20.0))
            .font_weight(FontWeight::SEMIBOLD)
    }

    fn ty_body(self) -> Self {
        self.font_family(FONT_SANS)
            .text_size(px(13.0))
            .line_height(px(18.0))
            .font_weight(FontWeight::NORMAL)
    }

    fn ty_cell(self) -> Self {
        self.font_family(FONT_SANS)
            .text_size(px(12.0))
            .line_height(px(16.0))
            .font_weight(FontWeight::NORMAL)
    }

    fn ty_table_hdr(self) -> Self {
        self.font_family(FONT_SANS)
            .text_size(px(11.0))
            .line_height(px(14.0))
            .font_weight(FontWeight::MEDIUM)
    }

    fn ty_meta(self) -> Self {
        self.font_family(FONT_SANS)
            .text_size(px(11.0))
            .line_height(px(15.0))
            .font_weight(FontWeight::NORMAL)
    }

    fn ty_micro(self) -> Self {
        self.font_family(FONT_SANS)
            .text_size(px(10.0))
            .line_height(px(14.0))
            .font_weight(FontWeight::MEDIUM)
    }

    fn ty_mono(self) -> Self {
        self.font_family(FONT_MONO)
            .text_size(px(12.0))
            .line_height(px(16.0))
            .font_weight(FontWeight::NORMAL)
    }
}

impl<T: Styled + Sized> TypographyExt for T {}

/// Cached OpenType tabular-figures (`tnum`) feature set so numeric columns never jitter.
pub fn tnum() -> FontFeatures {
    static TNUM: LazyLock<FontFeatures> =
        LazyLock::new(|| FontFeatures(Arc::new(vec![("tnum".to_string(), 1)])));
    TNUM.clone()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemeVariant {
    Dark,
    Light,
}

impl ThemeVariant {
    pub fn toggle(self) -> Self {
        match self {
            Self::Dark => Self::Light,
            Self::Light => Self::Dark,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub variant: ThemeVariant,
    pub bg: Hsla,
    pub layer: Hsla,
    pub layer_strong: Hsla,
    pub surface_solid: Hsla,
    pub control: Hsla,
    pub control_hover: Hsla,
    pub control_checked: Hsla,
    pub hover: Hsla,
    pub stroke: Hsla,
    pub stroke_strong: Hsla,
    pub fg: Hsla,
    pub fg_muted: Hsla,
    pub fg_faint: Hsla,
    pub accent: Hsla,
    pub on_accent: Hsla,
    pub cyan: Hsla,
    pub purple: Hsla,
    pub amber: Hsla,
    pub green: Hsla,
    pub rose: Hsla,
    pub danger: Hsla,
    pub heat_base: Hsla,
}

impl Palette {
    /// Argus-style translucent amber cell shading with clean deadzone.
    pub fn heat(&self, ratio: f32) -> Hsla {
        if ratio < 0.04 {
            transparent_black()
        } else {
            let clamped = ratio.clamp(0.0, 1.0);
            let alpha = match self.variant {
                ThemeVariant::Dark => 0.07 + 0.27 * clamped,
                ThemeVariant::Light => 0.06 + 0.24 * clamped,
            };
            self.heat_base.opacity(alpha)
        }
    }

    /// Proportional failure heat shading with clean deadzone for low counts.
    pub fn danger_heat(&self, ratio: f32) -> Hsla {
        if ratio < 0.08 {
            transparent_black()
        } else {
            self.danger.opacity(0.08 + 0.18 * ratio.clamp(0.0, 1.0))
        }
    }

    pub fn soft(&self, color: Hsla) -> Hsla {
        match self.variant {
            ThemeVariant::Dark => color.opacity(0.14),
            ThemeVariant::Light => color.opacity(0.11),
        }
    }
}

pub fn palette(variant: ThemeVariant) -> Palette {
    match variant {
        ThemeVariant::Dark => Palette {
            variant,
            bg: rgb(0x202020).into(),
            layer: Hsla::from(rgb(0xFFFFFF)).opacity(0.035),
            layer_strong: Hsla::from(rgb(0xFFFFFF)).opacity(0.06),
            surface_solid: rgb(0x27282D).into(),
            control: Hsla::from(rgb(0xFFFFFF)).opacity(0.06),
            control_hover: Hsla::from(rgb(0xFFFFFF)).opacity(0.085),
            control_checked: Hsla::from(rgb(0xFFFFFF)).opacity(0.12),
            hover: Hsla::from(rgb(0xFFFFFF)).opacity(0.045),
            stroke: Hsla::from(rgb(0xFFFFFF)).opacity(0.075),
            stroke_strong: Hsla::from(rgb(0xFFFFFF)).opacity(0.13),
            fg: rgb(0xF1F2F6).into(),
            fg_muted: rgb(0xA9ADBB).into(),
            fg_faint: rgb(0x6F7384).into(),
            accent: rgb(0x4CC2FF).into(),
            on_accent: rgb(0x00213B).into(),
            cyan: rgb(0x46CFF4).into(),
            purple: rgb(0x9B8CFF).into(),
            amber: rgb(0xF4B446).into(),
            green: rgb(0x4FD18B).into(),
            rose: rgb(0xFF7AA8).into(),
            danger: rgb(0xFF6A5C).into(),
            heat_base: rgb(0xF4AA3C).into(),
        },
        ThemeVariant::Light => Palette {
            variant,
            bg: rgb(0xF3F3F3).into(),
            layer: Hsla::from(rgb(0xFFFFFF)).opacity(0.55),
            layer_strong: Hsla::from(rgb(0xFFFFFF)).opacity(0.80),
            surface_solid: rgb(0xFFFFFF).into(),
            control: Hsla::from(rgb(0xFFFFFF)).opacity(0.72),
            control_hover: Hsla::from(rgb(0xFAFAFA)).opacity(0.65),
            control_checked: rgb(0xFFFFFF).into(),
            hover: Hsla::from(rgb(0x000000)).opacity(0.04),
            stroke: Hsla::from(rgb(0x000000)).opacity(0.075),
            stroke_strong: Hsla::from(rgb(0x000000)).opacity(0.14),
            fg: rgb(0x1B1C22).into(),
            fg_muted: rgb(0x4A4E5A).into(),
            fg_faint: rgb(0x6B7080).into(),
            accent: rgb(0x0067C0).into(),
            on_accent: rgb(0xFFFFFF).into(),
            cyan: rgb(0x0A8BBD).into(),
            purple: rgb(0x6A52EC).into(),
            amber: rgb(0xC27A00).into(),
            green: rgb(0x1F9D55).into(),
            rose: rgb(0xD6336C).into(),
            danger: rgb(0xC42B1C).into(),
            heat_base: rgb(0xF0A01E).into(),
        },
    }
}

/// Applies the Argus Windows 11 Fluent palette onto gpui-component's global Theme.
pub fn apply_theme(variant: ThemeVariant, cx: &mut App) {
    let mode = match variant {
        ThemeVariant::Dark => ThemeMode::Dark,
        ThemeVariant::Light => ThemeMode::Light,
    };
    Theme::change(mode, None, cx);
    let p = palette(variant);
    {
        let theme = Theme::global_mut(cx);
        theme.font_family = SharedString::from(FONT_SANS);
        theme.mono_font_family = SharedString::from(FONT_MONO);
        theme.mono_font_size = px(12.0);
        theme.radius = px(6.0);
        theme.radius_lg = px(8.0);
        theme.colors.background = p.bg;
        theme.colors.foreground = p.fg;
        theme.colors.title_bar = p.bg;
        theme.colors.title_bar_border = transparent_black();
        theme.colors.tab_bar = transparent_black();
        theme.colors.tab_bar_segmented = match variant {
            ThemeVariant::Dark => rgb(0x16171B).into(),
            ThemeVariant::Light => Hsla::from(rgb(0x000000)).opacity(0.06),
        };
        theme.colors.tab_foreground = p.fg_muted;
        theme.colors.tab_active = p.control_checked;
        theme.colors.tab_active_foreground = p.fg;
        theme.colors.progress_bar = p.accent;
        theme.colors.status_bar = p.bg;
        theme.colors.status_bar_border = p.stroke;
        theme.colors.popover = p.surface_solid;
        theme.colors.popover_foreground = p.fg;
        theme.colors.border = p.stroke;
        theme.colors.input = p.stroke_strong;
        theme.colors.ring = p.accent;
        theme.colors.primary = p.accent;
        theme.colors.primary_hover = p.accent.opacity(0.9);
        theme.colors.primary_active = p.accent.opacity(0.8);
        theme.colors.primary_foreground = p.on_accent;
        theme.colors.button_primary = p.accent;
        theme.colors.button_primary_hover = p.accent.opacity(0.9);
        theme.colors.button_primary_active = p.accent.opacity(0.8);
        theme.colors.button_primary_foreground = p.on_accent;
        theme.colors.button_secondary = p.control;
        theme.colors.button_secondary_hover = p.control_hover;
        theme.colors.button_secondary_foreground = p.fg;
        theme.colors.secondary = p.control;
        theme.colors.secondary_hover = p.control_hover;
        theme.colors.secondary_foreground = p.fg;
        theme.colors.muted = p.layer_strong;
        theme.colors.muted_foreground = p.fg_muted;
        theme.colors.accent = p.hover;
        theme.colors.accent_foreground = p.fg;
        theme.colors.chart_1 = p.cyan;
        theme.colors.chart_2 = p.green;
        theme.colors.chart_3 = p.purple;
        theme.colors.chart_4 = p.amber;
        theme.colors.chart_5 = p.rose;
        theme.colors.chart_grid = p.stroke;
        theme.tokens = ThemeTokens::from(&theme.colors);
    }
    Theme::sync_base(cx);
    cx.refresh_windows();
}
