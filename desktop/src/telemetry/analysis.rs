use std::collections::{HashMap, HashSet};
use std::path::Path;

use chrono::{Local, NaiveDate, TimeZone};
use gpui_kit::SharedString;

use super::{
    AlertKind, AlertSeverity, ClientRow, DAY_MS, DiagnosticAlert, IdleHost, MeasuredTotals,
    MetricEvent, PresetChoice, SavingsEstimate, SavingsParams, TimeBucket, TimeWindow,
    client_display_name,
};

const HOUR_MS: u64 = 3_600_000;
const LOOP_WINDOW_MS: u64 = 300_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FilterScope {
    Unfiltered,
    Filtered,
}

fn preset_rate(pid: &str) -> f64 {
    match pid {
        "claude" => 3.00,
        "chatgpt" => 2.50,
        _ => 1.25,
    }
}

fn preset_label(pid: &str) -> &'static str {
    match pid {
        "claude" => "Claude",
        "chatgpt" => "ChatGPT",
        _ => "Gemini",
    }
}

pub(crate) fn local_day_bounds_ms(day: NaiveDate) -> (u64, u64) {
    let start_ms = day
        .and_hms_opt(0, 0, 0)
        .and_then(|dt| Local.from_local_datetime(&dt).earliest())
        .map(|dt| dt.timestamp_millis().max(0) as u64)
        .unwrap_or(0);
    let next_day = day.succ_opt().unwrap_or(day);
    let end_ms = next_day
        .and_hms_opt(0, 0, 0)
        .and_then(|dt| Local.from_local_datetime(&dt).earliest())
        .map(|dt| dt.timestamp_millis().max(0) as u64)
        .unwrap_or_else(|| start_ms.saturating_add(DAY_MS));
    (start_ms, end_ms.max(start_ms.saturating_add(1)))
}

pub(crate) fn local_date_from_ms(ts_ms: u64) -> Option<NaiveDate> {
    Local
        .timestamp_millis_opt(ts_ms as i64)
        .earliest()
        .map(|dt| dt.date_naive())
}

fn is_shell_preamble_op(op: &str) -> bool {
    matches!(
        op,
        "cd" | "pwd" | "echo" | "printf" | "true" | "false" | "export" | "set" | "unset"
    )
}

pub(super) fn detect_idle_host_config_files(seen_clients: &HashSet<&str>) -> Vec<IdleHost> {
    let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) else {
        return Vec::new();
    };
    idle_host_config_files_in(Path::new(&home), seen_clients)
}

fn idle_host_config_files_in(home: &Path, seen_clients: &HashSet<&str>) -> Vec<IdleHost> {
    let candidates: [(&str, &str, &[&str]); 5] = [
        (
            "antigravity",
            "Antigravity",
            &[".gemini/config/mcp_config.json", ".gemini/antigravity/mcp_config.json"],
        ),
        ("claude-code", "Claude Code", &[".claude.json"]),
        ("codex", "Codex", &[".codex/config.toml"]),
        ("cursor", "Cursor", &[".cursor/mcp.json"]),
        ("opencode", "OpenCode", &[".config/opencode/opencode.jsonc"]),
    ];
    candidates
        .into_iter()
        .filter(|(id, _, paths)| {
            !seen_clients.contains(id) && paths.iter().any(|path| home.join(path).is_file())
        })
        .map(|(id, name, _)| IdleHost {
            id: id.to_string(),
            name: name.to_string(),
        })
        .collect()
}

pub(super) fn compute_savings(
    totals: &MeasuredTotals,
    by_client: &[ClientRow],
    params: &SavingsParams,
) -> SavingsEstimate {
    let shell_f = totals.shell_trimmed_b as f64 / params.shell_bytes_per_token.max(1.0);
    let web_f = totals.web_trimmed_b as f64 / params.web_bytes_per_token.max(1.0);
    let turn_f = (totals.turns_avoided as f64) * params.turn_k_tokens * 1000.0;
    let total_f = shell_f + web_f + turn_f;
    let time_sec = (totals.turns_avoided as f64) * params.turn_s
        + (totals.builtin_jobs as f64) * (params.spawn_ms / 1000.0);

    let (rate, label, blended, low_usd, high_usd) = match params.preset {
        PresetChoice::Gemini => {
            let m = (total_f / 1_000_000.0) * 1.25;
            (1.25, "Gemini", false, m, m)
        }
        PresetChoice::Claude => {
            let m = (total_f / 1_000_000.0) * 3.00;
            (3.00, "Claude", false, m, m)
        }
        PresetChoice::ChatGpt => {
            let m = (total_f / 1_000_000.0) * 2.50;
            (2.50, "ChatGPT", false, m, m)
        }
        PresetChoice::Custom => {
            let r = params.custom_rate_per_m.max(0.0);
            let m = (total_f / 1_000_000.0) * r;
            (r, "Custom", false, m, m)
        }
        PresetChoice::AutoBlend => {
            let mut denom = 0.0f64;
            let mut weighted = 0.0f64;
            let mut w_low = 0.0f64;
            let mut w_high = 0.0f64;
            let mut distinct: Vec<&'static str> = Vec::new();
            for c in by_client {
                let tok = (c.shell_trimmed_b as f64) / params.shell_bytes_per_token.max(1.0)
                    + (c.web_trimmed_b as f64) / params.web_bytes_per_token.max(1.0)
                    + (c.turns_avoided as f64) * params.turn_k_tokens * 1000.0;
                if tok <= 0.0 {
                    continue;
                }
                denom += tok;
                if let Some(pid) = c.preset_id {
                    let r = preset_rate(pid);
                    weighted += tok * r;
                    w_low += tok * r;
                    w_high += tok * r;
                    if !distinct.contains(&pid) {
                        distinct.push(pid);
                    }
                } else {
                    weighted += tok * 1.25;
                    w_low += tok * 1.25;
                    w_high += tok * 3.00;
                }
            }
            if denom <= 0.0 {
                (1.25, "Gemini", false, 0.0, 0.0)
            } else if distinct.len() == 1 && (w_low - w_high).abs() < 1e-6 {
                let r = weighted / denom;
                let m = (total_f / 1_000_000.0) * r;
                (r, preset_label(distinct[0]), false, m, m)
            } else {
                let r = weighted / denom;
                let m_low = (total_f / 1_000_000.0) * (w_low / denom);
                let m_high = (total_f / 1_000_000.0) * (w_high / denom);
                (r, "Mixed", true, m_low, m_high)
            }
        }
    };

    SavingsEstimate {
        total_tokens: total_f.round() as u64,
        rate_per_m: rate,
        money_usd: (total_f / 1_000_000.0) * rate,
        time_sec,
        preset_label: label,
        low_usd,
        high_usd,
        blended,
    }
}

pub(super) fn build_buckets(
    events: &[&MetricEvent],
    window: TimeWindow,
    drill_date: Option<NaiveDate>,
    now_ms: u64,
) -> Vec<TimeBucket> {
    let mut buckets: Vec<TimeBucket> = if let Some(day) = drill_date {
        let (start_ms, end_ms) = local_day_bounds_ms(day);
        let step = end_ms.saturating_sub(start_ms).div_ceil(24).max(1);
        (0..24u64)
            .map(|i| empty_bucket(start_ms + i * step, format!("{i:02}:00"), None))
            .collect()
    } else {
        match window {
            TimeWindow::H24 => {
                let start_ms = now_ms.saturating_sub(24 * HOUR_MS);
                (0..24u64)
                    .map(|i| {
                        let s = start_ms + i * HOUR_MS;
                        let lbl = Local
                            .timestamp_millis_opt(s as i64)
                            .earliest()
                            .map(|dt| dt.format("%H:%M").to_string())
                            .unwrap_or_else(|| format!("{i}h"));
                        empty_bucket(s, lbl, None)
                    })
                    .collect()
            }
            TimeWindow::D7 => {
                let today = local_date_from_ms(now_ms).unwrap_or_else(|| Local::now().date_naive());
                (0..7u64)
                    .rev()
                    .filter_map(|offset| today.checked_sub_days(chrono::Days::new(offset)))
                    .map(|d| {
                        let (s, _) = local_day_bounds_ms(d);
                        empty_bucket(s, d.format("%m-%d").to_string(), Some(d))
                    })
                    .collect()
            }
            TimeWindow::All => all_window_buckets(events, now_ms),
        }
    };
    fill_buckets(&mut buckets, events);
    buckets
}

fn empty_bucket(start_ms: u64, label: String, day: Option<NaiveDate>) -> TimeBucket {
    TimeBucket {
        start_ms,
        label: SharedString::from(label),
        day,
        events: 0,
        commands: 0,
        turns_avoided: 0,
        bytes_saved: 0,
        sent_b: 0,
        web_trimmed_b: 0,
        shell_trimmed_b: 0,
        builtin_jobs: 0,
        spills: 0,
        failures: 0,
    }
}

/// One bucket per local calendar day when the span fits in 31 days (labels are
/// unique dates); otherwise 14 equal spans whose labels are made unique so the
/// chart never folds two buckets onto one band.
fn all_window_buckets(events: &[&MetricEvent], now_ms: u64) -> Vec<TimeBucket> {
    let min_ts = events.iter().map(|e| e.ts).min().unwrap_or(now_ms);
    if let (Some(first), Some(last)) = (local_date_from_ms(min_ts), local_date_from_ms(now_ms)) {
        let span_days = last.signed_duration_since(first).num_days().max(0) as u64 + 1;
        if span_days <= 31 {
            return (0..span_days)
                .filter_map(|i| first.checked_add_days(chrono::Days::new(i)))
                .map(|d| {
                    let (s, _) = local_day_bounds_ms(d);
                    empty_bucket(s, d.format("%m-%d").to_string(), Some(d))
                })
                .collect();
        }
    }
    let total_span = now_ms.saturating_sub(min_ts).max(DAY_MS);
    let n = 14u64;
    let step = total_span.div_ceil(n).max(1);
    let start_ms = now_ms.saturating_sub(step * n);
    let mut out: Vec<TimeBucket> = Vec::with_capacity(n as usize);
    for i in 0..n {
        let s = start_ms + i * step;
        let d = local_date_from_ms(s);
        let mut lbl = d
            .map(|dt| dt.format("%m-%d").to_string())
            .unwrap_or_else(|| format!("#{}", i + 1));
        if out.iter().any(|b| b.label.as_ref() == lbl.as_str()) {
            lbl = Local
                .timestamp_millis_opt(s as i64)
                .earliest()
                .map(|dt| dt.format("%m-%d %Hh").to_string())
                .unwrap_or_else(|| format!("#{}", i + 1));
        }
        out.push(empty_bucket(s, lbl, d));
    }
    out
}

fn fill_buckets(buckets: &mut [TimeBucket], events: &[&MetricEvent]) {
    let Some(first_start) = buckets.first().map(|b| b.start_ms) else {
        return;
    };
    let last_idx = buckets.len() - 1;
    for ev in events {
        if ev.ts < first_start {
            continue;
        }
        let idx = buckets
            .partition_point(|b| b.start_ms <= ev.ts)
            .saturating_sub(1)
            .min(last_idx);
        let b = &mut buckets[idx];
        b.events += 1;
        b.commands += u64::from(ev.jobs);
        if ev.jobs > 1 {
            b.turns_avoided += u64::from(ev.jobs - 1);
        }
        let (web_trim, shell_trim) = super::split_trimmed_bytes(ev);
        b.bytes_saved += ev.effective_raw_b.saturating_sub(ev.sent_b);
        b.sent_b += ev.sent_b;
        b.web_trimmed_b += web_trim;
        b.shell_trimmed_b += shell_trim;
        b.builtin_jobs += u64::from(ev.builtin);
        if ev.spilled || ev.host_spill_risk {
            b.spills += 1;
        }
        b.failures += u64::from(ev.failed);
    }
}

pub(super) fn detect_alerts(
    filtered: &[&MetricEvent],
    totals: &MeasuredTotals,
    idle_hosts: &[IdleHost],
    scope: FilterScope,
    alerts_cleared_ms: u64,
) -> Vec<DiagnosticAlert> {
    let mut alerts = Vec::new();

    let mut fail_groups: HashMap<&str, Vec<&MetricEvent>> = HashMap::new();
    for ev in filtered {
        if ev.failed > 0 && ev.ts > alerts_cleared_ms && !ev.op_sig.is_empty() {
            fail_groups.entry(ev.op_sig.as_str()).or_default().push(ev);
        }
    }
    let mut loop_candidates: Vec<(u64, DiagnosticAlert)> = Vec::new();
    for (sig, mut list) in fail_groups {
        if list.len() < 3 {
            continue;
        }
        list.sort_by_key(|e| e.ts);
        let mut left = 0usize;
        let mut best_streak = 0usize;
        let mut best_sample = list[0];
        for right in 0..list.len() {
            while list[right].ts.saturating_sub(list[left].ts) > LOOP_WINDOW_MS {
                left += 1;
            }
            let streak = right - left + 1;
            if streak >= best_streak {
                best_streak = streak;
                best_sample = list[right];
            }
        }
        if best_streak >= 3 {
            let verbs = if best_sample.ops.is_empty() {
                "command".to_string()
            } else {
                let substantive: Vec<&str> = best_sample
                    .ops
                    .iter()
                    .map(String::as_str)
                    .filter(|op| !is_shell_preamble_op(op))
                    .collect();
                if substantive.is_empty() {
                    best_sample.ops.join(", ")
                } else {
                    substantive.join(", ")
                }
            };
            let sig_short: String = sig.chars().take(6).collect();
            let total = list.len();
            let latest_ts = list.last().map(|e| e.ts).unwrap_or(best_sample.ts);
            let disp = client_display_name(&best_sample.client);
            loop_candidates.push((
                latest_ts,
                DiagnosticAlert {
                    severity: AlertSeverity::Error,
                    kind: AlertKind::FailureLoop {
                        client: best_sample.client.clone(),
                        project: best_sample.project.clone(),
                        sig_prefix: sig_short.clone(),
                        streak: best_streak,
                        total,
                        verbs: verbs.clone(),
                    },
                    title: format!("Repeat failure loop ({best_streak}x in 5m)"),
                    detail: format!(
                        "{disp} failed {best_streak}x in 5m ({total}x total) running `{verbs}` in {} (sig {sig_short}).",
                        best_sample.project
                    ),
                },
            ));
        }
    }
    loop_candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, alert) in loop_candidates.into_iter().take(5) {
        alerts.push(alert);
    }

    let agy_risks: Vec<&MetricEvent> = filtered
        .iter()
        .copied()
        .filter(|e| e.host_spill_risk && e.ts > alerts_cleared_ms && e.client == "antigravity")
        .collect();
    if !agy_risks.is_empty() {
        alerts.push(DiagnosticAlert {
            severity: AlertSeverity::Warn,
            kind: AlertKind::HostSpillRisk {
                client: "antigravity".to_string(),
                count: agy_risks.len(),
                is_antigravity: true,
            },
            title: format!("Antigravity host spill risk ({}x)", agy_risks.len()),
            detail: "Responses exceeded 10 KB inline budget; pass smaller max_output_bytes or compact=true."
                .to_string(),
        });
    }

    let other_risks: Vec<&MetricEvent> = filtered
        .iter()
        .copied()
        .filter(|e| e.host_spill_risk && e.ts > alerts_cleared_ms && e.client != "antigravity")
        .collect();
    if !other_risks.is_empty() {
        let client = other_risks
            .first()
            .map(|e| e.client.clone())
            .unwrap_or_default();
        alerts.push(DiagnosticAlert {
            severity: AlertSeverity::Warn,
            kind: AlertKind::HostSpillRisk {
                client,
                count: other_risks.len(),
                is_antigravity: false,
            },
            title: format!("Host inline spill risk ({}x)", other_risks.len()),
            detail:
                "Responses exceeded 16 KB host inline cap; consider compact=true or smaller ranges."
                    .to_string(),
        });
    }

    let mut which_cnt = 0u64;
    let mut rg_cnt = 0u64;
    for ev in filtered {
        if ev.ts > alerts_cleared_ms {
            which_cnt += u64::from(ev.ext.repl.which);
            rg_cnt += u64::from(ev.ext.repl.rg);
        }
    }
    let candidates = which_cnt + rg_cnt;
    let total_jobs = totals.builtin_jobs + totals.external_jobs;
    let pct = (candidates * 100).checked_div(total_jobs).unwrap_or(0);
    if candidates >= 10 && pct >= 3 {
        let (top_op, top_with) = if rg_cnt >= which_cnt {
            ("findstr", "rg -N -F")
        } else {
            ("where", "which -a")
        };
        alerts.push(DiagnosticAlert {
            severity: if pct >= 10 {
                AlertSeverity::Warn
            } else {
                AlertSeverity::Info
            },
            kind: AlertKind::ExternalDrag {
                top_op: top_op.to_string(),
                top_with: top_with.to_string(),
                candidates,
                pct,
            },
            title: format!("{candidates} external jobs have built-in alternatives"),
            detail: format!(
                "Prefer `{top_with}` instead of `{top_op}` ({candidates}/{total_jobs} jobs, {pct}%)."
            ),
        });
    }

    if scope == FilterScope::Unfiltered && alerts_cleared_ms == 0 {
        for h in idle_hosts {
            alerts.push(DiagnosticAlert {
                severity: AlertSeverity::Info,
                kind: AlertKind::ConfiguredIdle {
                    client: h.id.clone(),
                    name: h.name.clone(),
                },
                title: format!("{} config file found", h.name),
                detail: "No matching activity in this ledger. File presence does not verify fastsh integration."
                    .to_string(),
            });
        }
    }

    alerts
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::format::format_markdown_summary;
    use crate::telemetry::{ExternalSummary, FilterSpec, LedgerReader, aggregate_snapshot};

    #[test]
    fn antigravity_config_presence_is_deduplicated_and_does_not_expose_profile_paths() {
        let home = std::env::temp_dir().join(format!(
            "fastsh-config-presence-test-{}-{}",
            std::process::id(),
            crate::telemetry::now_unix_ms()
        ));
        fs::create_dir(&home).unwrap();
        let shared = home.join(".gemini/config/mcp_config.json");
        let legacy = home.join(".gemini/antigravity/mcp_config.json");
        for path in [&shared, &legacy] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        let seen = HashSet::new();
        fs::write(&legacy, "synthetic presence, not JSON").unwrap();
        assert_eq!(idle_host_config_files_in(&home, &seen)[0].id, "antigravity");
        fs::write(&shared, "synthetic presence, not JSON").unwrap();
        assert_eq!(idle_host_config_files_in(&home, &seen).len(), 1);

        fs::remove_file(legacy).unwrap();
        let found = idle_host_config_files_in(&home, &seen);
        assert_eq!(found.len(), 1);
        let alerts = detect_alerts(
            &[],
            &MeasuredTotals::default(),
            &found,
            FilterScope::Unfiltered,
            0,
        );
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].title, "Antigravity config file found");
        assert!(alerts[0].detail.contains("No matching activity in this ledger"));
        assert!(!alerts[0].detail.contains(home.to_string_lossy().as_ref()));
        assert!(!alerts[0].detail.contains("mcp_config.json"));
        assert!(idle_host_config_files_in(&home, &HashSet::from(["antigravity"])).is_empty());
        fs::remove_dir_all(home).unwrap();
    }

    fn sample_event(
        ts: u64,
        client: &str,
        project: &str,
        failed: u32,
        op_sig: &str,
    ) -> MetricEvent {
        MetricEvent {
            v: 1,
            ts,
            client: client.to_string(),
            project: project.to_string(),
            tool: "run".to_string(),
            ops: vec!["cargo".to_string()],
            op_sig: op_sig.to_string(),
            jobs: 2,
            builtin: 1,
            external: 1,
            failed,
            timed_out: 0,
            reaped: 0,
            dag: false,
            web_hits: 0,
            web_cached: 0,
            effective_raw_b: 10_000,
            web_raw_b: 0,
            sent_b: 2_000,
            spilled: false,
            host_spill_risk: false,
            ms: 42,
            slowest_ms: 42,
            slowest_op: Some("cargo".to_string()),
            ext: ExternalSummary::default(),
        }
    }

    #[test]
    fn skips_corrupt_jsonl_lines_and_computes_savings() {
        let dir = std::env::temp_dir().join(format!("fastsh_desktop_test_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("metrics.jsonl");
        let e1 = serde_json::to_string(&sample_event(
            1_000_000,
            "antigravity",
            "demo",
            0,
            "abc1234567",
        ))
        .unwrap();
        let e2 = serde_json::to_string(&sample_event(
            1_005_000,
            "claude-code",
            "demo",
            0,
            "def9876543",
        ))
        .unwrap();
        fs::write(&path, format!("{e1}\n{{corrupt json\n{e2}\n")).unwrap();

        let mut reader = LedgerReader::new(path.clone());
        assert_eq!(reader.poll(), super::super::PollOutcome::Appended(2));
        let events = reader.events();
        assert_eq!(events.len(), 2);

        let filter = FilterSpec {
            window: TimeWindow::All,
            drill_date: None,
            client: None,
            project: None,
        };
        let snap = aggregate_snapshot(events, &filter, &SavingsParams::default(), 0, 1_010_000);
        assert_eq!(snap.totals.bytes_saved, 16_000);
        assert_eq!(snap.filtered_indices, vec![1, 0]);
        assert!(snap.savings_estimate.blended);
        assert!(snap.savings_estimate.money_usd > 0.0);

        let md = format_markdown_summary(&snap);
        assert!(md.contains("fastsh Telemetry (All)"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn all_window_uses_one_unique_bucket_per_local_day() {
        let now = 1_765_000_000_000u64;
        let day = 86_400_000u64;
        let events: Vec<MetricEvent> = [5 * day, 4 * day + 3_600_000, 4 * day, 2 * day, 60_000]
            .iter()
            .map(|off| sample_event(now - off, "codex", "repo", 0, "aa11bb22cc33dd44"))
            .collect();
        let refs: Vec<&MetricEvent> = events.iter().collect();
        let buckets = build_buckets(&refs, TimeWindow::All, None, now);
        let mut labels: Vec<&str> = buckets.iter().map(|b| b.label.as_ref()).collect();
        let total = labels.len();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), total, "bucket labels must be unique");
        assert!(buckets.iter().all(|b| b.day.is_some()));
        assert_eq!(buckets.iter().map(|b| b.events).sum::<u64>(), 5);
    }

    #[test]
    fn detects_failure_loop_and_spill_alerts_and_drill_buckets() {
        let now = 1_765_000_000_000u64;
        let mut events = vec![
            sample_event(now - 60_000, "antigravity", "repo", 1, "deadbeef11223344"),
            sample_event(now - 40_000, "antigravity", "repo", 1, "deadbeef11223344"),
            sample_event(now - 20_000, "antigravity", "repo", 1, "deadbeef11223344"),
        ];
        events[2].host_spill_risk = true;

        let day = local_date_from_ms(now).unwrap();
        let filter = FilterSpec {
            window: TimeWindow::D7,
            drill_date: Some(day),
            client: None,
            project: None,
        };
        let snap = aggregate_snapshot(&events, &filter, &SavingsParams::default(), 0, now);
        assert_eq!(snap.buckets.len(), 24);
        assert!(snap.alerts.iter().any(|a| matches!(
            &a.kind,
            AlertKind::FailureLoop { sig_prefix, streak: 3, .. } if sig_prefix == "deadbe"
        )));
        assert!(snap.alerts.iter().any(|a| matches!(
            &a.kind,
            AlertKind::HostSpillRisk {
                is_antigravity: true,
                count: 1,
                ..
            }
        )));
    }

    // Same measured totals and rates as the CLI and tests/ui_estimates.test.mjs.
    #[test]
    fn shared_savings_fixture_checks_only_displayed_estimates() {
        let row = |id: &str, preset_id, shell, web, turns| ClientRow {
            id: id.to_owned(),
            name: id.to_owned(),
            preset_id,
            last_seen_ms: None,
            commands: 1,
            turns_avoided: turns,
            bytes_saved: shell + web,
            web_trimmed_b: web,
            shell_trimmed_b: shell,
            avg_ms: 0,
            failed: 0,
        };
        let clients = [
            row("claude-code", Some("claude"), 3_300, 4_200, 0),
            row("antigravity", Some("gemini"), 3_300, 0, 1),
            row("cursor", None, 3_300, 0, 0),
        ];
        let totals = MeasuredTotals {
            shell_trimmed_b: 9_900, web_trimmed_b: 4_200, turns_avoided: 1,
            builtin_jobs: 1, ..Default::default()
        };
        let auto = SavingsParams::default();
        let mixed = compute_savings(&totals, &clients, &auto);
        assert_eq!(mixed.total_tokens, 14_000);
        assert!((mixed.rate_per_m - 1.5).abs() < 1e-9);
        assert!((mixed.money_usd - 0.021).abs() < 1e-9);
        assert!((mixed.low_usd - 0.021).abs() < 1e-9);
        assert!((mixed.high_usd - 0.02275).abs() < 1e-9);
        assert!((mixed.time_sec - 2.8).abs() < 1e-9);
        let zero = compute_savings(&MeasuredTotals::default(), &[], &auto);
        assert_eq!((zero.total_tokens, zero.money_usd), (0, 0.0));
        let custom = compute_savings(
            &MeasuredTotals { shell_trimmed_b: 3_300, ..Default::default() }, &[],
            &SavingsParams { preset: PresetChoice::Custom, custom_rate_per_m: 2.0, ..auto },
        );
        assert_eq!(custom.total_tokens, 1_000);
        assert!((custom.money_usd - 0.002).abs() < 1e-9);
        assert!((custom.low_usd - custom.high_usd).abs() < 1e-9);
    }

    #[test]
    fn long_client_rows_keep_the_same_ids_and_visible_codes_as_cli() {
        let a = "garden-inventory-weekly-reporting-host--ad2ea7c6";
        let b = "garden-inventory-weekly-reporting-host--a349d826";
        let old = "garden-inventory-weekly-reporting-host-team-west";
        let events = [a, b, old].map(|name| sample_event(1_000_000, name, "demo", 0, "abc"));
        let mut filter = FilterSpec {
            window: TimeWindow::All, drill_date: None, client: None, project: None,
        };
        let all = aggregate_snapshot(&events, &filter, &SavingsParams::default(), 0, 1_010_000);
        assert_eq!(all.by_client.len(), 3);
        assert!(format_markdown_summary(&all).contains("Garden Inventory Weekly Reporting Host · ad2ea7c6"));
        filter.client = Some(b.to_owned());
        let one = aggregate_snapshot(&events, &filter, &SavingsParams::default(), 0, 1_010_000);
        assert_eq!(one.by_client.len(), 1);
        assert_eq!(one.by_client[0].id, b);
        assert_eq!(one.by_client[0].name, "Garden Inventory Weekly Reporting Host · a349d826");
        assert_eq!(super::client_display_name("garden-inventory-weekly-reporting-host-deadbeef"),
            "Garden Inventory Weekly Reporting Host Deadbeef");
    }

    #[test]
    fn client_display_name_maps_official_agents_cli_and_slug_fallback() {
        assert_eq!(super::client_display_name("antigravity"), "Antigravity");
        assert_eq!(super::client_display_name("oh-my-pi"), "Oh-My-Pi");
        assert_eq!(super::client_display_name("pi"), "Pi");
        assert_eq!(super::client_display_name("cli"), "CLI");
        assert_eq!(super::client_display_name("other"), "Other");
        assert_eq!(super::client_display_name("codex"), "Codex CLI");
        assert_eq!(super::client_display_name("t3-code"), "T3 Code");
    }
}
