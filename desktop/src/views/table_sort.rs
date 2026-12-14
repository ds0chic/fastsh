use std::cmp::Ordering;

use crate::app::{DashboardApp, TraceCategory, TraceStatus};
use crate::telemetry::{MetricEvent, ProjectRow};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDir {
    Desc,
    Asc,
}

impl SortDir {
    pub fn toggle(self) -> Self {
        match self {
            Self::Desc => Self::Asc,
            Self::Asc => Self::Desc,
        }
    }

    pub fn arrow(self) -> &'static str {
        match self {
            Self::Desc => "▾",
            Self::Asc => "▴",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectSortCol {
    BytesSaved,
    Commands,
    TrimPct,
    AvgMs,
    FailPct,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceSortCol {
    Time,
    BytesSaved,
    Latency,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableSort<C> {
    pub col: C,
    pub dir: SortDir,
}

impl<C: Copy + PartialEq> TableSort<C> {
    pub fn toggle(&mut self, col: C) {
        if self.col == col {
            self.dir = self.dir.toggle();
        } else {
            self.col = col;
            self.dir = SortDir::Desc;
        }
    }

    pub fn indicator(&self, col: C) -> &'static str {
        if self.col == col {
            self.dir.arrow()
        } else {
            ""
        }
    }
}

fn project_trim_pct(p: &ProjectRow) -> f64 {
    if p.effective_raw_b > 0 {
        (p.bytes_saved as f64 * 100.0) / p.effective_raw_b as f64
    } else {
        0.0
    }
}

fn apply_dir(ord: Ordering, dir: SortDir) -> Ordering {
    match dir {
        SortDir::Asc => ord,
        SortDir::Desc => ord.reverse(),
    }
}

pub fn sort_projects(rows: &[ProjectRow], sort: TableSort<ProjectSortCol>) -> Vec<&ProjectRow> {
    let mut out: Vec<&ProjectRow> = rows.iter().collect();
    out.sort_by(|a, b| {
        let primary = match sort.col {
            ProjectSortCol::BytesSaved => a.bytes_saved.cmp(&b.bytes_saved),
            ProjectSortCol::Commands => a.commands.cmp(&b.commands),
            ProjectSortCol::TrimPct => project_trim_pct(a).total_cmp(&project_trim_pct(b)),
            ProjectSortCol::AvgMs => a.avg_ms.cmp(&b.avg_ms),
            ProjectSortCol::FailPct => a.fail_pct.total_cmp(&b.fail_pct),
        };
        apply_dir(primary, sort.dir).then_with(|| a.project.cmp(&b.project))
    });
    out
}

/// Filters ALL window-matched events, sorts before capping, returns `(rows, total_matched)`.
pub fn filter_and_sort_traces(
    app: &DashboardApp,
    cap: usize,
) -> (Vec<(usize, &MetricEvent)>, usize) {
    let events = app.reader.events();
    let q = app.trace_query.trim().to_ascii_lowercase();

    let mut matched: Vec<(usize, &MetricEvent)> = app
        .snapshot
        .filtered_indices
        .iter()
        .filter_map(|&idx| events.get(idx).map(|ev| (idx, ev)))
        .filter(|(_, ev)| {
            let cat_ok = match app.trace_category {
                TraceCategory::All => true,
                TraceCategory::Shell => {
                    matches!(ev.tool.as_str(), "run" | "cli") && ev.web_hits == 0
                }
                TraceCategory::Web => ev.web_hits > 0,
                TraceCategory::Batch => matches!(ev.tool.as_str(), "batch" | "run_batch"),
                TraceCategory::Session => ev.tool == "session",
            };
            if !cat_ok {
                return false;
            }
            let status_ok = match app.trace_status {
                TraceStatus::All => true,
                TraceStatus::Issues => ev.failed > 0 || ev.timed_out > 0,
                TraceStatus::Spills => ev.spilled || ev.host_spill_risk,
            };
            if !status_ok {
                return false;
            }
            if let Some(ref sig) = app.trace_sig
                && !ev.op_sig.starts_with(sig.as_str())
            {
                return false;
            }
            if !q.is_empty() {
                let in_proj = ev.project.to_ascii_lowercase().contains(&q);
                let in_client = ev.client.to_ascii_lowercase().contains(&q);
                let in_sig = ev.op_sig.to_ascii_lowercase().contains(&q);
                let in_ops = ev.ops.iter().any(|op| op.to_ascii_lowercase().contains(&q));
                if !in_proj && !in_client && !in_sig && !in_ops {
                    return false;
                }
            }
            true
        })
        .collect();

    let total_matched = matched.len();
    let sort = app.trace_sort;
    if !(sort.col == TraceSortCol::Time && sort.dir == SortDir::Desc) {
        matched.sort_by(|(ia, a), (ib, b)| {
            let primary = match sort.col {
                TraceSortCol::Time => a.ts.cmp(&b.ts),
                TraceSortCol::BytesSaved => a
                    .effective_raw_b
                    .saturating_sub(a.sent_b)
                    .cmp(&b.effective_raw_b.saturating_sub(b.sent_b)),
                TraceSortCol::Latency => a.ms.cmp(&b.ms),
            };
            apply_dir(primary, sort.dir).then_with(|| ib.cmp(ia))
        });
    }
    matched.truncate(cap);
    (matched, total_matched)
}
