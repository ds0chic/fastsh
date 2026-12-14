use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Lang {
    Zh,
    En,
    Ja,
}

impl Lang {
    pub fn next(self) -> Self {
        match self {
            Self::Zh => Self::En,
            Self::En => Self::Ja,
            Self::Ja => Self::Zh,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Zh => "中文",
            Self::En => "EN",
            Self::Ja => "日本語",
        }
    }
}

pub struct Copy;

impl Copy {
    pub fn live(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "实时",
            Lang::En => "LIVE",
            Lang::Ja => "ライブ",
        }
    }

    pub fn paused(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "已暂停",
            Lang::En => "PAUSED",
            Lang::Ja => "一時停止",
        }
    }

    pub fn time_saved(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "节省耗时",
            Lang::En => "Time Saved",
            Lang::Ja => "節約時間",
        }
    }

    pub fn money_saved(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "估算节省费用",
            Lang::En => "Est. Cost Saved",
            Lang::Ja => "推定削減コスト",
        }
    }

    pub fn context_saved(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "上下文压缩",
            Lang::En => "Context Saved",
            Lang::Ja => "コンテキスト削減",
        }
    }

    pub fn turns_avoided(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "减少轮次",
            Lang::En => "Turns Avoided",
            Lang::Ja => "削減ターン数",
        }
    }

    pub fn native_pct(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "内置执行",
            Lang::En => "Native",
            Lang::Ja => "ネイティブ",
        }
    }

    pub fn latency(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "延迟 Med/P95",
            Lang::En => "Med / P95",
            Lang::Ja => "遅延 Med/P95",
        }
    }

    pub fn compression(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "压缩率",
            Lang::En => "Compression",
            Lang::Ja => "圧縮率",
        }
    }

    pub fn failures(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "失败 / 超时",
            Lang::En => "Failed / Timeout",
            Lang::Ja => "失敗 / タイムアウト",
        }
    }

    pub fn spills(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "溢出 / 风险",
            Lang::En => "Spills / Risks",
            Lang::Ja => "スピル / リスク",
        }
    }

    pub fn tab_overview(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "总览",
            Lang::En => "Overview",
            Lang::Ja => "概要",
        }
    }

    pub fn tab_performance(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "趋势",
            Lang::En => "Performance",
            Lang::Ja => "パフォーマンス",
        }
    }

    pub fn tab_diagnostics(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "记录与异常",
            Lang::En => "Traces & Issues",
            Lang::Ja => "記録と異常",
        }
    }

    pub fn tab_projects(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "项目",
            Lang::En => "Projects",
            Lang::Ja => "プロジェクト",
        }
    }

    pub fn tab_trace(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "执行记录",
            Lang::En => "Traces",
            Lang::Ja => "トレース",
        }
    }

    pub fn tab_alerts(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "告警",
            Lang::En => "Alerts",
            Lang::Ja => "アラート",
        }
    }

    pub fn chart_bar(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "柱状图",
            Lang::En => "Bar",
            Lang::Ja => "棒グラフ",
        }
    }

    pub fn chart_area(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "面积图",
            Lang::En => "Area",
            Lang::Ja => "エリア",
        }
    }

    pub fn back_to_range(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "← 返回区间",
            Lang::En => "← Back",
            Lang::Ja => "← 戻る",
        }
    }

    pub fn clear_all(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "清除筛选",
            Lang::En => "Clear all",
            Lang::Ja => "すべて解除",
        }
    }

    pub fn copied(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "已复制",
            Lang::En => "Copied",
            Lang::Ja => "コピー済",
        }
    }

    pub fn clear_alerts(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "清空历史告警",
            Lang::En => "Clear Alerts",
            Lang::Ja => "アラート消去",
        }
    }

    pub fn no_alerts(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "系统运行健康，当前窗口无诊断告警。",
            Lang::En => "All systems nominal — no diagnostic alerts in this window.",
            Lang::Ja => "正常稼働中 — この期間に診断アラートはありません。",
        }
    }

    pub fn idle_hosts(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "已配置但暂无调用的宿主",
            Lang::En => "Configured / Idle Hosts",
            Lang::Ja => "設定済み・未呼び出しホスト",
        }
    }

    pub fn search_placeholder(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "搜索命令、项目、宿主 (Ctrl+F)",
            Lang::En => "Search ops, project, host (Ctrl+F)",
            Lang::Ja => "コマンド・プロジェクト検索 (Ctrl+F)",
        }
    }

    pub fn throughput(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "命令吞吐",
            Lang::En => "Throughput",
            Lang::Ja => "スループット",
        }
    }

    pub fn health_rate(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "运行健康",
            Lang::En => "Health",
            Lang::Ja => "健全性",
        }
    }

    pub fn healthy_ok(l: Lang) -> &'static str {
        match l {
            Lang::Zh => "运行健康",
            Lang::En => "Healthy",
            Lang::Ja => "正常稼働",
        }
    }
}
