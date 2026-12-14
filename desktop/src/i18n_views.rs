//! View-level copy: vitals, table headers, inspector, performance rail and alerts.

use crate::format::fmt_int;
use crate::i18n::{Copy, Lang};
use crate::telemetry::{
    AlertKind, AlertSeverity, DiagnosticAlert, TimeWindow, client_display_name,
};

fn pick(l: Lang, zh: &'static str, en: &'static str, ja: &'static str) -> &'static str {
    match l {
        Lang::Zh => zh,
        Lang::En => en,
        Lang::Ja => ja,
    }
}

impl Copy {
    pub fn window_label(w: TimeWindow, l: Lang) -> &'static str {
        match w {
            TimeWindow::H24 => pick(l, "24小时", "24h", "24時間"),
            TimeWindow::D7 => pick(l, "7天", "7d", "7日"),
            TimeWindow::All => pick(l, "全部", "All", "全期間"),
        }
    }

    pub fn hero_time_sub(l: Lang, builtin: u64, batches: u64) -> String {
        let (b, n) = (fmt_int(builtin), fmt_int(batches));
        match l {
            Lang::Zh => format!("{b} 内置 · {n} 批处理"),
            Lang::En => format!("{b} built-in · {n} batches"),
            Lang::Ja => format!("内蔵 {b} · バッチ {n}"),
        }
    }

    pub fn tokens_tune(l: Lang, tok: &str) -> String {
        match l {
            Lang::Zh => format!("{tok} tok · 点击调参"),
            Lang::En => format!("{tok} tok · click to tune"),
            Lang::Ja => format!("{tok} tok · クリック調整"),
        }
    }

    pub fn preset_name(label: &str, l: Lang) -> &str {
        match label {
            "Mixed" => pick(l, "混合", "Mixed", "混合"),
            "Custom" => pick(l, "自定义", "Custom", "カスタム"),
            other => other,
        }
    }

    pub fn ctx_split(l: Lang, web: &str, shell: &str) -> String {
        match l {
            Lang::Zh => format!("网页 {web} · 终端 {shell}"),
            Lang::En => format!("Web {web} · Shell {shell}"),
            Lang::Ja => format!("Web {web} · シェル {shell}"),
        }
    }

    pub fn turns_sub(l: Lang, cmds: u64, events: u64) -> String {
        let (c, e) = (fmt_int(cmds), fmt_int(events));
        match l {
            Lang::Zh => format!("{c} 命令 · {e} 调用"),
            Lang::En => format!("{c} cmds · {e} events"),
            Lang::Ja => format!("{c} 件 · {e} 回"),
        }
    }

    pub fn turns_ceiling(l: Lang, turns: u64) -> String {
        let t = fmt_int(turns);
        match l {
            Lang::Zh => format!("省 {t} 轮"),
            Lang::En => format!("-{t} turns"),
            Lang::Ja => format!("-{t} ターン"),
        }
    }

    pub fn health_sub(l: Lang, fail: u64, spill: u64) -> String {
        match l {
            Lang::Zh => format!("失败 {fail} · 溢出 {spill}"),
            Lang::En => format!("fail {fail} · spill {spill}"),
            Lang::Ja => format!("失敗 {fail} · スピル {spill}"),
        }
    }

    pub fn view_all_alerts(l: Lang, n: usize) -> String {
        match l {
            Lang::Zh => format!("查看全部 {n} 条告警"),
            Lang::En => format!("View all {n} alerts"),
            Lang::Ja => format!("全 {n} 件のアラートを表示"),
        }
    }

    pub fn alerts_cleared(l: Lang) -> &'static str {
        pick(
            l,
            "已清空历史告警",
            "Alerts cleared",
            "アラートを消去しました",
        )
    }

    pub fn no_activity(l: Lang) -> &'static str {
        pick(
            l,
            "当前时间窗口暂无活动",
            "No activity in this window",
            "この期間のアクティビティはありません",
        )
    }

    pub fn tip_bytes(l: Lang, saved: &str, sent: &str) -> String {
        match l {
            Lang::Zh => format!("节省 {saved} · 实发 {sent}"),
            Lang::En => format!("Saved {saved} · Sent {sent}"),
            Lang::Ja => format!("削減 {saved} · 送信 {sent}"),
        }
    }

    pub fn tip_counts(l: Lang, cmds: u64, turns: u64, fail: u64, spill: u64) -> String {
        match l {
            Lang::Zh => format!("命令 {cmds} · 减少轮次 {turns} · 失败 {fail} · 溢出 {spill}"),
            Lang::En => {
                format!("Cmds {cmds} · Turns avoided {turns} · Fail {fail} · Spill {spill}")
            }
            Lang::Ja => {
                format!("コマンド {cmds} · 削減ターン {turns} · 失敗 {fail} · スピル {spill}")
            }
        }
    }

    pub fn drill_hint(l: Lang) -> &'static str {
        pick(
            l,
            "点击日期查看当天 24 小时明细",
            "Click a day to drill into 24h",
            "日付をクリックで 24 時間詳細",
        )
    }

    pub fn chip_host(l: Lang) -> &'static str {
        pick(l, "宿主", "Host", "ホスト")
    }

    pub fn chip_project(l: Lang) -> &'static str {
        pick(l, "项目", "Project", "プロジェクト")
    }

    pub fn chip_day(l: Lang) -> &'static str {
        pick(l, "日期", "Day", "日付")
    }

    pub fn chip_sig(l: Lang) -> &'static str {
        pick(l, "签名", "sig", "署名")
    }

    pub fn severity(s: AlertSeverity, l: Lang) -> &'static str {
        match s {
            AlertSeverity::Error => pick(l, "错误", "ERROR", "エラー"),
            AlertSeverity::Warn => pick(l, "警告", "WARN", "警告"),
            AlertSeverity::Info => pick(l, "提示", "INFO", "情報"),
        }
    }

    pub fn alert_action(kind: &AlertKind, l: Lang) -> &'static str {
        match kind {
            AlertKind::FailureLoop { .. } => pick(
                l,
                "查看失败记录 →",
                "Inspect failing trace →",
                "失敗履歴を確認 →",
            ),
            AlertKind::HostSpillRisk { .. } => {
                pick(l, "查看溢出记录 →", "Inspect spills →", "スピルを確認 →")
            }
            AlertKind::ExternalDrag { .. } => pick(
                l,
                "查找可替换调用 →",
                "Find replaceable calls →",
                "置換候補を探す →",
            ),
            AlertKind::ConfiguredIdle { .. } => pick(
                l,
                "查看配置文件线索 →",
                "Show config file hints →",
                "設定ファイルの検出結果を表示 →",
            ),
        }
    }

    pub fn alert_title(a: &DiagnosticAlert, l: Lang) -> String {
        if l == Lang::En {
            return a.title.clone();
        }
        let zh = l == Lang::Zh;
        match &a.kind {
            AlertKind::FailureLoop { streak, .. } if zh => {
                format!("重复失败循环（5 分钟内 {streak} 次）")
            }
            AlertKind::FailureLoop { streak, .. } => format!("失敗ループ（5 分間で {streak} 回）"),
            AlertKind::HostSpillRisk {
                count,
                is_antigravity: true,
                ..
            } if zh => format!("Antigravity 溢出风险（{count} 次）"),
            AlertKind::HostSpillRisk { count, .. } if zh => {
                format!("宿主内联溢出风险（{count} 次）")
            }
            AlertKind::HostSpillRisk { count, .. } => {
                format!("ホスト出力スピルリスク（{count} 回）")
            }
            AlertKind::ExternalDrag { candidates, .. } if zh => {
                format!("{candidates} 次外部调用可改用内置命令")
            }
            AlertKind::ExternalDrag { candidates, .. } => {
                format!("外部ジョブ {candidates} 件に内蔵代替あり")
            }
            AlertKind::ConfiguredIdle { name, .. } if zh => format!("发现 {name} 配置文件"),
            AlertKind::ConfiguredIdle { name, .. } => format!("{name} の設定ファイルを検出"),
        }
    }

    pub fn alert_detail(a: &DiagnosticAlert, l: Lang) -> String {
        if l == Lang::En {
            return a.detail.clone();
        }
        let zh = l == Lang::Zh;
        match &a.kind {
            AlertKind::FailureLoop {
                client,
                project,
                sig_prefix,
                streak,
                total,
                verbs,
            } => {
                let host = client_display_name(client);
                if zh {
                    format!(
                        "{host} 在 {project} 执行 `{verbs}` 时 5 分钟内失败 {streak} 次（累计 {total} 次，签名 {sig_prefix}）。"
                    )
                } else {
                    format!(
                        "{host} が {project} で `{verbs}` を 5 分間に {streak} 回失敗（累計 {total} 回、署名 {sig_prefix}）。"
                    )
                }
            }
            AlertKind::HostSpillRisk {
                is_antigravity: true,
                ..
            } => pick(
                l,
                "响应超出 10 KB 内联预算；请调小 max_output_bytes 或启用 compact=true。",
                "",
                "応答が 10 KB 上限を超過。compact=true を指定してください。",
            )
            .to_owned(),
            AlertKind::HostSpillRisk { .. } => pick(
                l,
                "响应超出宿主 16 KB 内联上限；建议启用 compact=true 或缩小读取范围。",
                "",
                "応答が 16 KB 上限を超過。compact=true を検討してください。",
            )
            .to_owned(),
            AlertKind::ExternalDrag {
                top_op,
                top_with,
                candidates,
                pct,
            } if zh => {
                format!("建议用 `{top_with}` 替代 `{top_op}`（{candidates} 次，占比 {pct}%）。")
            }
            AlertKind::ExternalDrag {
                top_op,
                top_with,
                candidates,
                pct,
            } => {
                format!("`{top_op}` の代わりに `{top_with}` を推奨（{candidates} 件、{pct}%）。")
            }
            AlertKind::ConfiguredIdle { .. } => pick(
                l,
                "当前账本中没有匹配的活动；文件存在不代表已接入 fastsh。",
                "",
                "この台帳に一致するアクティビティはありません。設定ファイルだけでは fastsh 連携は確認できません。",
            )
            .to_owned(),
        }
    }

    pub fn estimator_title(l: Lang) -> &'static str {
        pick(
            l,
            "费率与换算参数",
            "Savings estimator",
            "見積もりパラメータ",
        )
    }

    pub fn preset_auto(l: Lang) -> &'static str {
        pick(l, "自动混合", "Auto blend", "自動ブレンド")
    }

    pub fn preset_custom(l: Lang) -> &'static str {
        pick(l, "自定义", "Custom", "カスタム")
    }

    pub fn reset_default(l: Lang) -> &'static str {
        pick(l, "恢复默认", "Reset", "既定に戻す")
    }

    pub fn step_rate(l: Lang) -> &'static str {
        pick(l, "自定义 $/M", "Custom $/M", "カスタム $/M")
    }

    pub fn step_shell_bpt(l: Lang) -> &'static str {
        pick(l, "终端 B/tok", "Shell B/tok", "シェル B/tok")
    }

    pub fn step_turn_k(l: Lang) -> &'static str {
        pick(l, "单轮 k-tok", "Turn k-tok", "1 ターン k-tok")
    }

    pub fn step_turn_s(l: Lang) -> &'static str {
        pick(l, "单轮秒数", "Turn sec", "1 ターン秒数")
    }

    pub fn no_hosts(l: Lang) -> &'static str {
        pick(
            l,
            "当前时间窗口暂无宿主调用记录。",
            "No host telemetry recorded in this window.",
            "この期間のホスト記録はありません。",
        )
    }

    pub fn no_projects(l: Lang) -> &'static str {
        pick(
            l,
            "当前时间窗口暂无项目记录。",
            "No project telemetry in this window.",
            "この期間のプロジェクト記録はありません。",
        )
    }

    pub fn no_traces(l: Lang) -> &'static str {
        pick(
            l,
            "没有匹配的执行记录。",
            "No matching execution traces.",
            "一致する実行記録はありません。",
        )
    }

    pub fn n_cmds(l: Lang, n: u64) -> String {
        match l {
            Lang::Zh => format!("{} 条命令", fmt_int(n)),
            Lang::En => format!("{} cmds", fmt_int(n)),
            Lang::Ja => format!("{} 件", fmt_int(n)),
        }
    }

    pub fn default_preset(l: Lang) -> &'static str {
        pick(l, "默认", "default", "既定")
    }

    pub fn rel_time(ts_ms: u64, now_ms: u64, l: Lang) -> String {
        let s = now_ms.saturating_sub(ts_ms) / 1000;
        let (n, unit) = match s {
            0..5 => return pick(l, "刚刚", "just now", "たった今").to_owned(),
            5..60 => (s, 0),
            60..3600 => (s / 60, 1),
            3600..86_400 => (s / 3600, 2),
            _ => (s / 86_400, 3),
        };
        let units = match l {
            Lang::Zh => ["秒前", "分钟前", "小时前", "天前"],
            Lang::En => ["s ago", "m ago", "h ago", "d ago"],
            Lang::Ja => ["秒前", "分前", "時間前", "日前"],
        };
        let sep = if l == Lang::En { "" } else { " " };
        format!("{n}{sep}{}", units[unit])
    }

    pub fn trace_cat(i: usize, l: Lang) -> &'static str {
        match i {
            1 => pick(l, "终端", "Shell", "シェル"),
            2 => pick(l, "网页", "Web", "Web"),
            3 => pick(l, "批处理", "Batch", "バッチ"),
            4 => pick(l, "会话", "Session", "セッション"),
            _ => pick(l, "全部", "All", "すべて"),
        }
    }

    pub fn trace_status(i: usize, l: Lang) -> &'static str {
        match i {
            1 => pick(l, "异常", "Issues", "問題"),
            2 => pick(l, "溢出", "Spills", "スピル"),
            _ => pick(l, "全部", "All", "すべて"),
        }
    }

    pub fn trace_fail(l: Lang, n: u32) -> String {
        match l {
            Lang::Zh => format!("失败 {n}"),
            Lang::En => format!("fail {n}"),
            Lang::Ja => format!("失敗 {n}"),
        }
    }

    pub fn trace_timeout(l: Lang, n: u32) -> String {
        match l {
            Lang::Zh => format!("超时 {n}"),
            Lang::En => format!("timeout {n}"),
            Lang::Ja => format!("タイムアウト {n}"),
        }
    }

    pub fn fail_short(l: Lang) -> &'static str {
        pick(l, "失败", "fail", "失敗")
    }

    pub fn timeout_short(l: Lang) -> &'static str {
        pick(l, "超时", "timeout", "タイムアウト")
    }

    pub fn empty_ledger_title(l: Lang) -> &'static str {
        pick(
            l,
            "等待首条 fastsh 遥测数据",
            "Waiting for first fastsh telemetry event",
            "最初の fastsh テレメトリを待機中",
        )
    }

    pub fn empty_ledger_desc(l: Lang) -> &'static str {
        pick(
            l,
            "在任意已接入的 AI 客户端执行 fastsh 命令后，界面会自动刷新显示。",
            "Run any fastsh command in a connected AI client and metrics will stream in automatically.",
            "接続済み AI クライアントで fastsh コマンドを実行すると自動で表示されます。",
        )
    }

    pub fn refresh_now(l: Lang) -> &'static str {
        pick(l, "立即刷新", "Refresh now", "今すぐ更新")
    }

    pub fn trace_spill(l: Lang) -> &'static str {
        pick(l, "溢出", "spill", "スピル")
    }

    pub fn trace_ok(l: Lang) -> &'static str {
        pick(l, "正常", "OK", "正常")
    }

    pub fn inspector_title(l: Lang) -> &'static str {
        pick(l, "环境与热点", "Hotspots & Env", "環境とホットスポット")
    }

    pub fn host_details_title(l: Lang) -> &'static str {
        pick(l, "宿主详情", "Host Details", "ホスト詳細")
    }

    pub fn diag_inspector_title(l: Lang) -> &'static str {
        pick(l, "异常与慢调用", "Issues & Slow Ops", "異常と遅延呼び出し")
    }

    pub fn active_alerts_title(l: Lang) -> &'static str {
        pick(l, "活跃告警", "Active Alerts", "アクティブアラート")
    }

    pub fn top_projects_title(l: Lang) -> &'static str {
        pick(
            l,
            "高频项目 Top 5",
            "Top 5 Projects",
            "主要プロジェクト Top 5",
        )
    }

    pub fn env_specs_title(l: Lang) -> &'static str {
        pick(l, "遥测环境", "Telemetry Env", "テレメトリ環境")
    }

    pub fn view_traces_btn(l: Lang) -> &'static str {
        pick(l, "查看记录 →", "View Traces →", "記録を表示 →")
    }

    pub fn clear_filter_btn(l: Lang) -> &'static str {
        pick(l, "取消筛选", "Clear Filter", "絞込解除")
    }

    pub fn filtered_badge(l: Lang) -> &'static str {
        pick(l, "已筛选", "Filtered", "絞込中")
    }

    pub fn slowest_top_title(l: Lang) -> &'static str {
        pick(l, "最慢调用 Top 5", "Slowest Top 5", "最遅呼び出し Top 5")
    }

    pub fn recent_fail_title(l: Lang) -> &'static str {
        pick(l, "最近失败", "Recent Failures", "最近の失敗")
    }

    pub fn filter_by(l: Lang, what: &str, name: &str) -> String {
        match l {
            Lang::Zh => format!("仅看{what}：{name}"),
            Lang::En => format!("Filter {what}: {name}"),
            Lang::Ja => format!("{what}で絞込：{name}"),
        }
    }

    pub fn col_ops(l: Lang) -> &'static str {
        pick(l, "操作 / 命令", "Operation", "操作")
    }

    pub fn col_ratio(l: Lang) -> &'static str {
        pick(l, "压缩", "Ratio", "圧縮")
    }

    pub fn col_saved(l: Lang) -> &'static str {
        pick(l, "节省", "Saved", "削減")
    }

    pub fn col_latency(l: Lang) -> &'static str {
        pick(l, "耗时", "Latency", "所要")
    }

    pub fn col_status(l: Lang) -> &'static str {
        pick(l, "状态", "Status", "状態")
    }

    pub fn col_time(l: Lang) -> &'static str {
        pick(l, "时间", "When", "時刻")
    }
}
