use crate::telemetry::DashboardSnapshot;

/// Formats a byte count into a human-readable string (`B`, `KB`, `MB`, `GB`).
pub fn fmt_bytes(b: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let v = b as f64;
    if v >= GB {
        format!("{:.2} GB", v / GB)
    } else if v >= MB {
        format!("{:.1} MB", v / MB)
    } else if v >= KB {
        format!("{:.1} KB", v / KB)
    } else {
        format!("{b} B")
    }
}

/// Formats an integer with thousands separators (`1909` -> `1,909`).
pub fn fmt_int(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Formats seconds into compact duration (`ms`, `s`, `m`, `h`).
pub fn fmt_duration_sec(sec: f64) -> String {
    if sec < 1.0 {
        format!("{:.0} ms", sec * 1000.0)
    } else if sec < 60.0 {
        format!("{sec:.1}s")
    } else if sec < 3600.0 {
        let mins = (sec / 60.0).floor() as u64;
        let rem = (sec % 60.0).round() as u64;
        if rem == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m {rem}s")
        }
    } else {
        let hrs = (sec / 3600.0).floor() as u64;
        let mins = ((sec % 3600.0) / 60.0).round() as u64;
        if mins == 0 {
            format!("{hrs}h")
        } else {
            format!("{hrs}h {mins}m")
        }
    }
}

/// Formats USD amount cleanly (`$0.00`, `$12.34`, `$1.2k`).
pub fn fmt_usd(usd: f64) -> String {
    if usd >= 1000.0 {
        format!("${:.2}k", usd / 1000.0)
    } else if usd >= 0.01 {
        format!("${usd:.2}")
    } else if usd > 0.0 {
        format!("${usd:.3}")
    } else {
        "$0.00".to_string()
    }
}

/// Formats token counts compactly (`850`, `12.4K`, `1.8M`).
pub fn fmt_tokens(tok: u64) -> String {
    if tok >= 1_000_000 {
        format!("{:.2}M", tok as f64 / 1_000_000.0)
    } else if tok >= 1_000 {
        format!("{:.1}K", tok as f64 / 1_000.0)
    } else {
        format!("{tok}")
    }
}

/// Formats milliseconds concisely.
pub fn fmt_ms(ms: u64) -> String {
    if ms >= 1000 {
        format!("{:.2}s", ms as f64 / 1000.0)
    } else {
        format!("{ms}ms")
    }
}

/// Generates a compact Markdown summary of the current telemetry snapshot.
pub fn format_markdown_summary(snap: &DashboardSnapshot) -> String {
    let t = &snap.totals;
    let est = &snap.savings_estimate;
    let mut out = String::with_capacity(512);
    out.push_str(&format!(
        "## fastsh Telemetry ({})\n\n",
        snap.window.label()
    ));
    out.push_str(&format!(
        "- **Time saved**: {} ({} turns avoided, {} built-in jobs)\n",
        fmt_duration_sec(est.time_sec),
        t.turns_avoided,
        t.builtin_jobs
    ));
    out.push_str(&format!(
        "- **Money saved**: {} ({} @ ${:.2}/M, {} tokens)\n",
        fmt_usd(est.money_usd),
        est.preset_label,
        est.rate_per_m,
        fmt_tokens(est.total_tokens)
    ));
    out.push_str(&format!(
        "- **Context saved**: {} ({} raw -> {} sent, {:.1}x compression)\n",
        fmt_bytes(t.bytes_saved),
        fmt_bytes(t.effective_raw_b),
        fmt_bytes(t.sent_b),
        t.compression_ratio
    ));
    out.push_str(&format!(
        "- **Health**: {:.1}% native | Med {} / P95 {} | {} failed | {} spills\n",
        t.builtin_pct,
        fmt_ms(t.median_ms),
        fmt_ms(t.p95_ms),
        t.failed_jobs,
        t.spills
    ));
    if !snap.by_client.is_empty() {
        out.push_str("\n### Top Hosts\n");
        for c in snap.by_client.iter().take(5) {
            out.push_str(&format!(
                "- **{}**: {} saved, {} cmds, {} failed\n",
                c.name,
                fmt_bytes(c.bytes_saved),
                c.commands,
                c.failed
            ));
        }
    }
    if !snap.alerts.is_empty() {
        out.push_str("\n### Alerts\n");
        for a in &snap.alerts {
            out.push_str(&format!(
                "- [{}] {}: {}\n",
                a.severity.label(),
                a.title,
                a.detail
            ));
        }
    }
    out
}
