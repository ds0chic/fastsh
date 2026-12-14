#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod format;
mod i18n;
mod i18n_views;
mod prefs;
mod telemetry;
mod theme;
mod views;

use std::path::PathBuf;

use gpui_kit::assets::Assets;
use gpui_kit::component::TitleBar;
use gpui_kit::{AppContext as _, Bounds, WindowBounds, WindowOptions, px, size};

use crate::app::{ActiveTab, DashboardApp};
use crate::telemetry::default_ledger_path;
use crate::theme::ThemeVariant;

struct LaunchConfig {
    ledger_path: PathBuf,
    initial_tab: Option<ActiveTab>,
    theme_override: Option<ThemeVariant>,
}

fn parse_launch_args(
    args: impl IntoIterator<Item = std::ffi::OsString>,
    metrics_override: Option<String>,
) -> LaunchConfig {
    let mut cfg = LaunchConfig {
        ledger_path: metrics_override
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(default_ledger_path),
        initial_tab: None,
        theme_override: None,
    };
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let Some(flag) = arg.to_str() else {
            continue;
        };
        match flag {
            "--ledger" => {
                if let Some(path) = args.next() {
                    cfg.ledger_path = PathBuf::from(path);
                }
            }
            "--tab" => {
                if let Some(tab) = args.next().and_then(|v| v.to_str().map(str::to_owned)) {
                    cfg.initial_tab = Some(match tab.as_str() {
                        "performance" | "perf" => ActiveTab::Performance,
                        "projects" => ActiveTab::Projects,
                        "diagnostics" | "trace" | "alerts" => ActiveTab::Diagnostics,
                        _ => ActiveTab::Overview,
                    });
                }
            }
            "--theme" => {
                if let Some(theme) = args.next().and_then(|v| v.to_str().map(str::to_owned)) {
                    cfg.theme_override = match theme.as_str() {
                        "light" => Some(ThemeVariant::Light),
                        "dark" => Some(ThemeVariant::Dark),
                        _ => None,
                    };
                }
            }
            _ => {}
        }
    }
    cfg
}

fn main() {
    let cfg = parse_launch_args(
        std::env::args_os().skip(1),
        std::env::var("FASTSH_METRICS_PATH").ok(),
    );
    gpui_kit::application().with_assets(Assets).run(move |cx| {
        gpui_kit::init(cx);
        let mut options = WindowOptions {
            window_min_size: Some(size(px(960.0), px(640.0))),
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(1240.0), px(780.0)),
                cx,
            ))),
            ..TitleBar::window_options()
        };
        options.focus = true;
        if let Err(err) = gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| {
                DashboardApp::new(
                    cfg.ledger_path,
                    cfg.initial_tab,
                    cfg.theme_override,
                    window,
                    cx,
                )
            })
        }) {
            eprintln!("failed to open fastsh-desktop window: {err}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn ledger_uses_the_same_precedence_as_the_cli_override_contract() {
        let explicit = parse_launch_args(
            [OsString::from("--ledger"), OsString::from("explicit path.jsonl")],
            Some("ignored-env.jsonl".into()),
        );
        assert_eq!(explicit.ledger_path, PathBuf::from("explicit path.jsonl"));

        let env = parse_launch_args([], Some("  synthetic ledger.jsonl  ".into()));
        assert_eq!(env.ledger_path, PathBuf::from("synthetic ledger.jsonl"));

        for unset_or_empty in [None, Some(String::new()), Some(" \t ".into())] {
            assert_eq!(
                parse_launch_args([], unset_or_empty).ledger_path,
                default_ledger_path()
            );
        }
    }
}
