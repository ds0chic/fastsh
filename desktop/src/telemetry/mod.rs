mod analysis;
mod reader;

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::NaiveDate;
use gpui_kit::SharedString;
use serde::{Deserialize, Serialize};

pub use reader::{LedgerReader, PollOutcome};

use analysis::{
    FilterScope, build_buckets, compute_savings, detect_alerts, detect_idle_host_config_files,
    local_day_bounds_ms,
};

const DAY_MS: u64 = 86_400_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricEvent {
    pub v: u8,
    pub ts: u64,
    pub client: String,
    pub project: String,
    pub tool: String,
    #[serde(default)]
    pub ops: Vec<String>,
    #[serde(default)]
    pub op_sig: String,
    pub jobs: u32,
    pub builtin: u32,
    pub external: u32,
    pub failed: u32,
    pub timed_out: u32,
    #[serde(default)]
    pub reaped: u32,
    #[serde(default)]
    pub dag: bool,
    #[serde(default)]
    pub web_hits: u32,
    #[serde(default)]
    pub web_cached: u32,
    #[serde(default)]
    pub effective_raw_b: u64,
    #[serde(default)]
    pub web_raw_b: u64,
    #[serde(default)]
    pub sent_b: u64,
    #[serde(default)]
    pub spilled: bool,
    #[serde(default)]
    pub host_spill_risk: bool,
    pub ms: u64,
    #[serde(default)]
    pub slowest_ms: u64,
    #[serde(default)]
    pub slowest_op: Option<String>,
    #[serde(default)]
    pub ext: ExternalSummary,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExternalSummary {
    #[serde(default)]
    pub repl: ReplacementCounts,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReplacementCounts {
    #[serde(rename = "where:which")]
    pub which: u32,
    #[serde(rename = "findstr:rg")]
    pub rg: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimeWindow {
    H24,
    D7,
    All,
}

impl TimeWindow {
    pub fn label(self) -> &'static str {
        match self {
            Self::H24 => "24h",
            Self::D7 => "7d",
            Self::All => "All",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertSeverity {
    Error,
    Warn,
    Info,
}

impl AlertSeverity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warn => "WARN",
            Self::Info => "INFO",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlertKind {
    FailureLoop {
        client: String,
        project: String,
        sig_prefix: String,
        streak: usize,
        total: usize,
        verbs: String,
    },
    HostSpillRisk {
        client: String,
        count: usize,
        is_antigravity: bool,
    },
    ExternalDrag {
        top_op: String,
        top_with: String,
        candidates: u64,
        pct: u64,
    },
    ConfiguredIdle {
        client: String,
        name: String,
    },
}

#[derive(Debug, Clone)]
pub struct DiagnosticAlert {
    pub severity: AlertSeverity,
    pub kind: AlertKind,
    pub title: String,
    pub detail: String,
}

#[derive(Debug, Clone, Default)]
pub struct MeasuredTotals {
    pub events: u64,
    pub commands: u64,
    pub batches: u64,
    pub dag_batches: u64,
    pub turns_avoided: u64,
    pub builtin_jobs: u64,
    pub external_jobs: u64,
    pub builtin_pct: f64,
    pub failed_jobs: u64,
    pub timed_out_jobs: u64,
    pub web_hits: u64,
    pub web_cached: u64,
    pub effective_raw_b: u64,
    pub web_raw_b: u64,
    pub sent_b: u64,
    pub bytes_saved: u64,
    pub web_trimmed_b: u64,
    pub shell_trimmed_b: u64,
    pub compression_ratio: f64,
    pub median_ms: u64,
    pub p95_ms: u64,
    pub spills: u64,
    pub host_spill_risks: u64,
    pub spill_events: u64,
}

#[derive(Debug, Clone)]
pub struct TimeBucket {
    pub start_ms: u64,
    pub label: SharedString,
    pub day: Option<NaiveDate>,
    pub events: u64,
    pub commands: u64,
    pub turns_avoided: u64,
    pub bytes_saved: u64,
    pub sent_b: u64,
    pub web_trimmed_b: u64,
    pub shell_trimmed_b: u64,
    pub builtin_jobs: u64,
    pub spills: u64,
    pub failures: u64,
}

#[derive(Debug, Clone)]
pub struct ClientRow {
    pub id: String,
    pub name: String,
    pub preset_id: Option<&'static str>,
    pub last_seen_ms: Option<u64>,
    pub commands: u64,
    pub turns_avoided: u64,
    pub bytes_saved: u64,
    pub web_trimmed_b: u64,
    pub shell_trimmed_b: u64,
    pub avg_ms: u64,
    pub failed: u64,
}

#[derive(Debug, Clone)]
pub struct IdleHost {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct ProjectRow {
    pub project: String,
    pub commands: u64,
    pub bytes_saved: u64,
    pub effective_raw_b: u64,
    pub fail_pct: f64,
    pub avg_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PresetChoice {
    AutoBlend,
    Gemini,
    Claude,
    ChatGpt,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavingsParams {
    pub preset: PresetChoice,
    pub custom_rate_per_m: f64,
    pub spawn_ms: f64,
    pub turn_s: f64,
    pub shell_bytes_per_token: f64,
    pub web_bytes_per_token: f64,
    pub turn_k_tokens: f64,
}

impl Default for SavingsParams {
    fn default() -> Self {
        Self {
            preset: PresetChoice::AutoBlend,
            custom_rate_per_m: 1.25,
            spawn_ms: 300.0,
            turn_s: 2.5,
            shell_bytes_per_token: 3.3,
            web_bytes_per_token: 4.2,
            turn_k_tokens: 10.0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SavingsEstimate {
    pub total_tokens: u64,
    pub rate_per_m: f64,
    pub money_usd: f64,
    pub time_sec: f64,
    pub preset_label: &'static str,
    pub low_usd: f64,
    pub high_usd: f64,
    pub blended: bool,
}

#[derive(Debug, Clone)]
pub struct FilterSpec {
    pub window: TimeWindow,
    pub drill_date: Option<NaiveDate>,
    pub client: Option<String>,
    pub project: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DashboardSnapshot {
    pub window: TimeWindow,
    pub now_ms: u64,
    pub total_ledger_events: u64,
    pub totals: MeasuredTotals,
    pub savings_estimate: SavingsEstimate,
    pub buckets: Vec<TimeBucket>,
    pub by_client: Vec<ClientRow>,
    pub idle_hosts: Vec<IdleHost>,
    pub by_project: Vec<ProjectRow>,
    pub alerts: Vec<DiagnosticAlert>,
    pub filtered_indices: Vec<usize>,
    pub slowest_top5: Vec<usize>,
    pub recent_failures: Vec<usize>,
}

/// Preserve the desktop's existing data directory for its own preferences.
pub(crate) fn desktop_data_dir() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local).join("fastsh");
    }
    if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("fastsh");
    }
    PathBuf::new()
}

#[cfg(any(windows, test))]
fn windows_default_ledger_path(
    local_app_data: Result<String, std::env::VarError>,
    temp_dir: impl FnOnce() -> PathBuf,
) -> PathBuf {
    local_app_data
        .ok()
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(temp_dir)
        .join("fastsh")
        .join("metrics.jsonl")
}

/// On Windows, use the same default ledger as the CLI.
pub fn default_ledger_path() -> PathBuf {
    #[cfg(windows)]
    {
        windows_default_ledger_path(std::env::var("LOCALAPPDATA"), std::env::temp_dir)
    }
    #[cfg(not(windows))]
    {
        desktop_data_dir().join("metrics.jsonl")
    }
}

/// Returns current Unix epoch time in milliseconds.
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(super) fn split_trimmed_bytes(ev: &MetricEvent) -> (u64, u64) {
    let saved = ev.effective_raw_b.saturating_sub(ev.sent_b);
    let web_share = ev.web_raw_b.min(ev.effective_raw_b);
    if ev.effective_raw_b > 0 && saved > 0 {
        let wt = ((saved as f64) * (web_share as f64 / ev.effective_raw_b as f64)).round() as u64;
        let wt = wt.min(saved);
        (wt, saved.saturating_sub(wt))
    } else {
        (0, 0)
    }
}

// Only this reserved shape is generated for long names. Ordinary IDs
// (including natural hex words) keep their existing title-case presentation.
fn long_client_parts(id: &str) -> Option<(&str, &str)> {
    let (prefix, code) = id.split_once("--")?;
    ((37..=38).contains(&prefix.len())
        && prefix.split('-').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
        && code.len() == 8
        && code.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f')))
        .then_some((prefix, code))
}

fn title_case_slug(id: &str) -> String {
    let mut parts = Vec::new();
    for seg in id.split(['-', '_']) {
        if seg.is_empty() {
            continue;
        }
        let mut chars = seg.chars();
        if let Some(first) = chars.next() {
            let mut word = String::new();
            for ch in first.to_uppercase() {
                word.push(ch);
            }
            word.push_str(chars.as_str());
            parts.push(word);
        }
    }
    if parts.is_empty() {
        "Other".to_owned()
    } else {
        parts.join(" ")
    }
}

pub fn client_display_name(id: &str) -> Cow<'static, str> {
    match id {
        "antigravity" => Cow::Borrowed("Antigravity"),
        "claude-code" => Cow::Borrowed("Claude Code"),
        "claude-desktop" => Cow::Borrowed("Claude Desktop"),
        "cursor" => Cow::Borrowed("Cursor"),
        "devin" => Cow::Borrowed("Devin"),
        "windsurf" => Cow::Borrowed("Windsurf"),
        "codex" => Cow::Borrowed("Codex CLI"),
        "zcode" => Cow::Borrowed("ZCode"),
        "dsh" => Cow::Borrowed("DSH"),
        "grok" => Cow::Borrowed("Grok"),
        "hermes" => Cow::Borrowed("Hermes"),
        "opencode" => Cow::Borrowed("OpenCode"),
        "muse" => Cow::Borrowed("Muse"),
        "oh-my-pi" | "omp" => Cow::Borrowed("Oh-My-Pi"),
        "pi" => Cow::Borrowed("Pi"),
        "openclaw" => Cow::Borrowed("OpenClaw"),
        "minimax-code" => Cow::Borrowed("MiniMax Code"),
        "kimi-code" => Cow::Borrowed("Kimi Code"),
        "copilot-cli" => Cow::Borrowed("Copilot CLI"),
        "codebuddy" => Cow::Borrowed("CodeBuddy"),
        "qoder-cli" => Cow::Borrowed("Qoder CLI"),
        "strata" => Cow::Borrowed("Strata"),
        "vscode" => Cow::Borrowed("VS Code"),
        "cli" | "fastsh-cli" => Cow::Borrowed("CLI"),
        "" | "other" | "unknown" => Cow::Borrowed("Other"),
        _ => Cow::Owned(match long_client_parts(id) {
            Some((prefix, code)) => format!("{} · {code}", title_case_slug(prefix)),
            None => title_case_slug(id),
        }),
    }
}

fn client_default_preset(id: &str) -> Option<&'static str> {
    match id {
        "antigravity" => Some("gemini"),
        "claude-code" | "claude-desktop" => Some("claude"),
        "codex" => Some("chatgpt"),
        _ => None,
    }
}

/// Aggregates ledger events into a complete `DashboardSnapshot` using local time boundaries.
fn latency_percentiles(latencies: &mut [u64]) -> (u64, u64) {
    if latencies.is_empty() {
        return (0, 0);
    }
    latencies.sort_unstable();
    let median = latencies[latencies.len() / 2];
    let p95_idx = (latencies.len() * 95)
        .div_ceil(100)
        .saturating_sub(1)
        .min(latencies.len() - 1);
    (median, latencies[p95_idx].max(median))
}

pub fn aggregate_snapshot(
    all_events: &[MetricEvent],
    filter: &FilterSpec,
    params: &SavingsParams,
    alerts_cleared_ms: u64,
    now_ms: u64,
) -> DashboardSnapshot {
    let (win_start, win_end) = if let Some(day) = filter.drill_date {
        let (s, e) = local_day_bounds_ms(day);
        (Some(s), Some(e))
    } else {
        match filter.window {
            TimeWindow::H24 => (Some(now_ms.saturating_sub(DAY_MS)), None),
            TimeWindow::D7 => (Some(now_ms.saturating_sub(7 * DAY_MS)), None),
            TimeWindow::All => (None, None),
        }
    };

    let mut seen_all: HashSet<&str> = HashSet::new();
    for ev in all_events {
        seen_all.insert(ev.client.as_str());
    }

    let filtered_pairs: Vec<(usize, &MetricEvent)> = all_events
        .iter()
        .enumerate()
        .filter(|(_, ev)| {
            if let Some(s) = win_start
                && ev.ts < s
            {
                return false;
            }
            if let Some(e) = win_end
                && ev.ts >= e
            {
                return false;
            }
            if let Some(ref c) = filter.client
                && &ev.client != c
            {
                return false;
            }
            if let Some(ref p) = filter.project
                && &ev.project != p
            {
                return false;
            }
            true
        })
        .collect();
    let filtered: Vec<&MetricEvent> = filtered_pairs.iter().map(|(_, ev)| *ev).collect();

    let mut totals = MeasuredTotals::default();
    let mut latencies: Vec<u64> = Vec::with_capacity(filtered.len());

    struct ClientAcc {
        last_seen: u64,
        events: u64,
        commands: u64,
        turns_avoided: u64,
        bytes_saved: u64,
        web_trimmed_b: u64,
        shell_trimmed_b: u64,
        total_ms: u64,
        failed: u64,
    }
    struct ProjAcc {
        events: u64,
        commands: u64,
        bytes_saved: u64,
        raw_b: u64,
        total_ms: u64,
        failed_jobs: u64,
    }

    let mut client_map: HashMap<&str, ClientAcc> = HashMap::new();
    let mut proj_map: HashMap<&str, ProjAcc> = HashMap::new();

    for ev in &filtered {
        totals.events += 1;
        totals.commands += u64::from(ev.jobs);
        if ev.jobs > 1 {
            totals.batches += 1;
            totals.turns_avoided += u64::from(ev.jobs - 1);
            if ev.dag {
                totals.dag_batches += 1;
            }
        }
        totals.builtin_jobs += u64::from(ev.builtin);
        totals.external_jobs += u64::from(ev.external);
        totals.failed_jobs += u64::from(ev.failed);
        totals.timed_out_jobs += u64::from(ev.timed_out);
        totals.web_hits += u64::from(ev.web_hits);
        totals.web_cached += u64::from(ev.web_cached);
        totals.effective_raw_b += ev.effective_raw_b;
        totals.web_raw_b += ev.web_raw_b;
        totals.sent_b += ev.sent_b;
        let saved = ev.effective_raw_b.saturating_sub(ev.sent_b);
        totals.bytes_saved += saved;

        let (web_trim, shell_trim) = split_trimmed_bytes(ev);
        totals.web_trimmed_b += web_trim;
        totals.shell_trimmed_b += shell_trim;

        if ev.spilled {
            totals.spills += 1;
        }
        if ev.host_spill_risk {
            totals.host_spill_risks += 1;
        }
        if ev.spilled || ev.host_spill_risk {
            totals.spill_events += 1;
        }
        latencies.push(ev.ms);

        let ca = client_map.entry(ev.client.as_str()).or_insert(ClientAcc {
            last_seen: 0,
            events: 0,
            commands: 0,
            turns_avoided: 0,
            bytes_saved: 0,
            web_trimmed_b: 0,
            shell_trimmed_b: 0,
            total_ms: 0,
            failed: 0,
        });
        ca.last_seen = ca.last_seen.max(ev.ts);
        ca.events += 1;
        ca.commands += u64::from(ev.jobs);
        if ev.jobs > 1 {
            ca.turns_avoided += u64::from(ev.jobs - 1);
        }
        ca.bytes_saved += saved;
        ca.web_trimmed_b += web_trim;
        ca.shell_trimmed_b += shell_trim;
        ca.total_ms += ev.ms;
        ca.failed += u64::from(ev.failed);

        let pa = proj_map.entry(ev.project.as_str()).or_insert(ProjAcc {
            events: 0,
            commands: 0,
            bytes_saved: 0,
            raw_b: 0,
            total_ms: 0,
            failed_jobs: 0,
        });
        pa.events += 1;
        pa.commands += u64::from(ev.jobs);
        pa.bytes_saved += saved;
        pa.raw_b += ev.effective_raw_b;
        pa.total_ms += ev.ms;
        pa.failed_jobs += u64::from(ev.failed);
    }

    let total_jobs = totals.builtin_jobs + totals.external_jobs;
    totals.builtin_pct = if total_jobs > 0 {
        (totals.builtin_jobs as f64 * 100.0) / total_jobs as f64
    } else {
        100.0
    };
    totals.compression_ratio = if totals.sent_b > 0 {
        totals.effective_raw_b as f64 / totals.sent_b as f64
    } else {
        1.0
    };
    (totals.median_ms, totals.p95_ms) = latency_percentiles(&mut latencies);

    let mut by_client: Vec<ClientRow> = client_map
        .into_iter()
        .map(|(id, c)| ClientRow {
            id: id.to_string(),
            name: client_display_name(id).into_owned(),
            preset_id: client_default_preset(id),
            last_seen_ms: Some(c.last_seen),
            commands: c.commands,
            turns_avoided: c.turns_avoided,
            bytes_saved: c.bytes_saved,
            web_trimmed_b: c.web_trimmed_b,
            shell_trimmed_b: c.shell_trimmed_b,
            avg_ms: c.total_ms.checked_div(c.events).unwrap_or(0),
            failed: c.failed,
        })
        .collect();
    by_client.sort_by(|a, b| {
        b.bytes_saved
            .cmp(&a.bytes_saved)
            .then_with(|| b.commands.cmp(&a.commands))
    });

    let mut by_project: Vec<ProjectRow> = proj_map
        .into_iter()
        .map(|(proj, p)| ProjectRow {
            project: proj.to_string(),
            commands: p.commands,
            bytes_saved: p.bytes_saved,
            effective_raw_b: p.raw_b,
            fail_pct: if p.commands > 0 {
                (p.failed_jobs as f64 * 100.0) / p.commands as f64
            } else {
                0.0
            },
            avg_ms: p.total_ms.checked_div(p.events).unwrap_or(0),
        })
        .collect();
    by_project.sort_by(|a, b| {
        b.bytes_saved
            .cmp(&a.bytes_saved)
            .then_with(|| b.commands.cmp(&a.commands))
    });

    let savings_estimate = compute_savings(&totals, &by_client, params);
    let buckets = build_buckets(&filtered, filter.window, filter.drill_date, now_ms);
    let idle_hosts = detect_idle_host_config_files(&seen_all);
    let scope =
        if filter.client.is_some() || filter.project.is_some() || filter.drill_date.is_some() {
            FilterScope::Filtered
        } else {
            FilterScope::Unfiltered
        };
    let alerts = detect_alerts(&filtered, &totals, &idle_hosts, scope, alerts_cleared_ms);

    let filtered_indices: Vec<usize> = filtered_pairs.iter().rev().map(|(i, _)| *i).collect();
    let mut slow_pairs: Vec<(usize, u64)> =
        filtered_pairs.iter().map(|(i, ev)| (*i, ev.ms)).collect();
    slow_pairs.sort_by_key(|(i, ms)| (Reverse(*ms), Reverse(*i)));
    let slowest_top5: Vec<usize> = slow_pairs.into_iter().take(5).map(|(i, _)| i).collect();
    let recent_failures: Vec<usize> = filtered_pairs
        .iter()
        .rev()
        .filter(|(_, ev)| ev.failed > 0 || ev.timed_out > 0)
        .take(4)
        .map(|(i, _)| *i)
        .collect();

    DashboardSnapshot {
        window: filter.window,
        now_ms,
        total_ledger_events: all_events.len() as u64,
        totals,
        savings_estimate,
        buckets,
        by_client,
        idle_hosts,
        by_project,
        alerts,
        filtered_indices,
        slowest_top5,
        recent_failures,
    }
}

#[cfg(test)]
mod tests {
    use super::{latency_percentiles, windows_default_ledger_path};
    use std::env::VarError;
    use std::path::PathBuf;

    #[test]
    fn two_events_use_the_cli_latency_percentile_convention() {
        let mut latencies = [100, 12];
        assert_eq!(latency_percentiles(&mut latencies), (100, 100));
        assert_eq!(latency_percentiles(&mut []), (0, 0));
    }

    #[test]
    fn windows_default_ledger_keeps_nonblank_local_app_data_verbatim() {
        let home = "  nonblank profile  ";
        let path = windows_default_ledger_path(Ok(home.into()), || {
            panic!("a nonblank local app directory should not use the temp directory")
        });
        assert_eq!(
            path,
            PathBuf::from(home).join("fastsh").join("metrics.jsonl")
        );
    }

    #[test]
    fn windows_default_ledger_uses_temp_without_valid_local_app_data() {
        let expected = PathBuf::from("fixture-temp")
            .join("fastsh")
            .join("metrics.jsonl");
        for value in [
            Ok(String::new()),
            Ok(" \t ".into()),
            Err(VarError::NotPresent),
            Err(VarError::NotUnicode("fixture".into())),
        ] {
            assert_eq!(
                windows_default_ledger_path(value, || PathBuf::from("fixture-temp")),
                expected
            );
        }
    }
}
