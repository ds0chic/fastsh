use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::app::ChartKind;
use crate::i18n::Lang;
use crate::telemetry::{SavingsParams, TimeWindow, default_ledger_path};
use crate::theme::ThemeVariant;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UserPrefs {
    pub theme: ThemeVariant,
    pub lang: Lang,
    pub window: TimeWindow,
    pub chart_kind: ChartKind,
    pub show_inspector: bool,
    pub alerts_expanded: bool,
    pub savings_params: SavingsParams,
}

impl Default for UserPrefs {
    fn default() -> Self {
        Self {
            theme: ThemeVariant::Dark,
            lang: Lang::Zh,
            window: TimeWindow::D7,
            chart_kind: ChartKind::Area,
            show_inspector: true,
            alerts_expanded: true,
            savings_params: SavingsParams::default(),
        }
    }
}

pub fn default_prefs_path() -> PathBuf {
    default_ledger_path().with_file_name("desktop-prefs.json")
}

fn clean_clamp(v: f64, default: f64, min: f64, max: f64) -> f64 {
    if v.is_finite() {
        v.clamp(min, max)
    } else {
        default
    }
}

/// Clamps hand-edited or legacy JSON floats so calculations never hit `NaN` or `/ 0`.
pub fn sanitize_savings(s: &mut SavingsParams) {
    let d = SavingsParams::default();
    s.custom_rate_per_m = clean_clamp(s.custom_rate_per_m, d.custom_rate_per_m, 0.25, 30.0);
    s.spawn_ms = clean_clamp(s.spawn_ms, d.spawn_ms, 0.0, 5000.0);
    s.turn_s = clean_clamp(s.turn_s, d.turn_s, 0.5, 15.0);
    s.shell_bytes_per_token =
        clean_clamp(s.shell_bytes_per_token, d.shell_bytes_per_token, 1.5, 8.0);
    s.web_bytes_per_token = clean_clamp(s.web_bytes_per_token, d.web_bytes_per_token, 1.5, 10.0);
    s.turn_k_tokens = clean_clamp(s.turn_k_tokens, d.turn_k_tokens, 1.0, 50.0);
}

pub fn load_prefs(path: &Path) -> UserPrefs {
    let Ok(raw) = fs::read_to_string(path) else {
        return UserPrefs::default();
    };
    let mut prefs = serde_json::from_str::<UserPrefs>(&raw).unwrap_or_default();
    sanitize_savings(&mut prefs.savings_params);
    prefs
}

pub fn save_prefs(path: &Path, prefs: &UserPrefs) {
    if let Some(parent) = path.parent()
        && let Err(err) = fs::create_dir_all(parent)
    {
        eprintln!("failed to create prefs dir: {err}");
        return;
    }
    match serde_json::to_string_pretty(prefs) {
        Ok(json) => {
            if let Err(err) = fs::write(path, json) {
                eprintln!("failed to save prefs: {err}");
            }
        }
        Err(err) => eprintln!("failed to serialize prefs: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefs_roundtrip_and_sanitize_corrupt_values() {
        let dir = std::env::temp_dir().join(format!("fastsh_prefs_test_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("desktop-prefs.json");

        let mut prefs = UserPrefs {
            theme: ThemeVariant::Light,
            lang: Lang::En,
            window: TimeWindow::All,
            chart_kind: ChartKind::Bar,
            show_inspector: false,
            alerts_expanded: false,
            ..UserPrefs::default()
        };
        prefs.savings_params.custom_rate_per_m = 999.0;
        prefs.savings_params.shell_bytes_per_token = 0.0;
        save_prefs(&path, &prefs);

        let loaded = load_prefs(&path);
        assert_eq!(loaded.theme, ThemeVariant::Light);
        assert_eq!(loaded.lang, Lang::En);
        assert_eq!(loaded.window, TimeWindow::All);
        assert!(!loaded.show_inspector);
        assert_eq!(loaded.savings_params.custom_rate_per_m, 30.0);
        assert_eq!(loaded.savings_params.shell_bytes_per_token, 1.5);

        fs::write(&path, "{not valid json").unwrap();
        let fallback = load_prefs(&path);
        assert_eq!(fallback.theme, ThemeVariant::Dark);
        assert_eq!(fallback.lang, Lang::Zh);

        let _ = fs::remove_dir_all(dir);
    }
}
