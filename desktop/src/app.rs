use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_kit::base::animation::ease_out_cubic;
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::collapsible::Collapsible;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{
    Animation, AnimationExt as _, AppContext as _, ClipboardItem, Context, ElementId, Entity,
    FocusHandle, Focusable as _, InteractiveElement as _, IntoElement, KeyDownEvent,
    ParentElement as _, Render, Styled, Window, div, px,
};
use serde::{Deserialize, Serialize};

use crate::format::format_markdown_summary;
use crate::i18n::{Copy, Lang};
use crate::prefs::{UserPrefs, default_prefs_path, load_prefs, save_prefs};
use crate::telemetry::{
    AlertKind, DashboardSnapshot, FilterSpec, LedgerReader, PollOutcome, SavingsParams, TimeWindow,
    aggregate_snapshot, now_unix_ms,
};
use crate::theme::{ThemeVariant, apply_theme, palette, tnum};
use crate::views::table_sort::{ProjectSortCol, SortDir, TableSort, TraceSortCol};
use crate::views::{chrome, diagnostics, estimator, overview, performance, projects};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveTab {
    Overview = 0,
    Performance = 1,
    Projects = 2,
    Diagnostics = 3,
}

impl ActiveTab {
    pub fn next(self) -> Self {
        match self {
            Self::Overview => Self::Performance,
            Self::Performance => Self::Projects,
            Self::Projects => Self::Diagnostics,
            Self::Diagnostics => Self::Overview,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Overview => Self::Diagnostics,
            Self::Performance => Self::Overview,
            Self::Projects => Self::Performance,
            Self::Diagnostics => Self::Projects,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PerfMetric {
    ContextSaved,
    Commands,
    TurnsAvoided,
    Failures,
    Spills,
}

impl PerfMetric {
    pub fn index(self) -> usize {
        match self {
            Self::ContextSaved => 0,
            Self::Commands => 1,
            Self::TurnsAvoided => 2,
            Self::Failures => 3,
            Self::Spills => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChartKind {
    Bar,
    Area,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveState {
    Live,
    Paused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceCategory {
    All,
    Shell,
    Web,
    Batch,
    Session,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceStatus {
    All,
    Issues,
    Spills,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecomputeMode {
    Interactive,
    SilentLive,
    SilentParams,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct KpiAnim {
    pub time_sec: f64,
    pub money_usd: f64,
    pub bytes_saved: f64,
    pub turns_avoided: f64,
    pub commands: f64,
    pub from_time: f64,
    pub from_money: f64,
    pub from_bytes: f64,
    pub from_turns: f64,
    pub from_commands: f64,
    pub to_time: f64,
    pub to_money: f64,
    pub to_bytes: f64,
    pub to_turns: f64,
    pub to_commands: f64,
}

impl KpiAnim {
    fn set_target(&mut self, snap: &DashboardSnapshot) {
        self.from_time = self.time_sec;
        self.from_money = self.money_usd;
        self.from_bytes = self.bytes_saved;
        self.from_turns = self.turns_avoided;
        self.from_commands = self.commands;
        self.to_time = snap.savings_estimate.time_sec;
        self.to_money = snap.savings_estimate.money_usd;
        self.to_bytes = snap.totals.bytes_saved as f64;
        self.to_turns = snap.totals.turns_avoided as f64;
        self.to_commands = snap.totals.commands as f64;
    }

    fn snap_to(&mut self, snap: &DashboardSnapshot) {
        self.set_target(snap);
        self.time_sec = self.to_time;
        self.money_usd = self.to_money;
        self.bytes_saved = self.to_bytes;
        self.turns_avoided = self.to_turns;
        self.commands = self.to_commands;
    }

    fn apply_progress(&mut self, t: f64) {
        let ease = 1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(4);
        self.time_sec = self.from_time + (self.to_time - self.from_time) * ease;
        self.money_usd = self.from_money + (self.to_money - self.from_money) * ease;
        self.bytes_saved = self.from_bytes + (self.to_bytes - self.from_bytes) * ease;
        self.turns_avoided = self.from_turns + (self.to_turns - self.from_turns) * ease;
        self.commands = self.from_commands + (self.to_commands - self.from_commands) * ease;
    }
}

pub struct DashboardApp {
    pub theme: ThemeVariant,
    pub lang: Lang,
    pub live_state: LiveState,
    pub active_tab: ActiveTab,
    pub perf_metric: PerfMetric,
    pub chart_kind: ChartKind,
    pub show_inspector: bool,
    pub show_estimator: bool,
    pub alerts_expanded: bool,
    pub filter: FilterSpec,
    pub savings_params: SavingsParams,
    pub idle_hosts_expanded: bool,
    pub copied_feedback: bool,
    pub trace_input: Entity<InputState>,
    pub trace_query: String,
    pub trace_category: TraceCategory,
    pub trace_status: TraceStatus,
    pub trace_sig: Option<String>,
    pub project_sort: TableSort<ProjectSortCol>,
    pub trace_sort: TableSort<TraceSortCol>,
    pub selected_host: Option<String>,
    pub selected_trace: Option<(usize, u64)>,
    pub reader: LedgerReader,
    pub alerts_cleared_ms: u64,
    pub snapshot: DashboardSnapshot,
    pub anim: KpiAnim,
    pub anim_epoch: u64,
    pub chart_epoch: u64,
    pub tab_epoch: u64,
    prefs_path: PathBuf,
    persisted_prefs: UserPrefs,
    focus_handle: FocusHandle,
}

impl DashboardApp {
    pub fn new(
        ledger_path: PathBuf,
        initial_tab: Option<ActiveTab>,
        theme_override: Option<ThemeVariant>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let prefs_path = default_prefs_path();
        let persisted_prefs = load_prefs(&prefs_path);
        let theme = theme_override.unwrap_or(persisted_prefs.theme);
        let lang = persisted_prefs.lang;
        apply_theme(theme, cx);

        let mut reader = LedgerReader::new(ledger_path);
        reader.poll();
        let alerts_cleared_ms = reader.read_alerts_cleared_ms();
        let filter = FilterSpec {
            window: persisted_prefs.window,
            drill_date: None,
            client: None,
            project: None,
        };
        let savings_params = persisted_prefs.savings_params;
        let snapshot = aggregate_snapshot(
            reader.events(),
            &filter,
            &savings_params,
            alerts_cleared_ms,
            now_unix_ms(),
        );
        let mut anim = KpiAnim::default();
        anim.set_target(&snapshot);

        let trace_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(Copy::search_placeholder(lang)));

        let sub = cx.subscribe(&trace_input, |this, state, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.trace_query = state.read(cx).value().to_string();
                cx.notify();
            }
        });
        sub.detach();

        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

        let mut app = Self {
            theme,
            lang,
            live_state: LiveState::Live,
            active_tab: initial_tab.unwrap_or(ActiveTab::Overview),
            perf_metric: PerfMetric::ContextSaved,
            chart_kind: persisted_prefs.chart_kind,
            show_inspector: persisted_prefs.show_inspector,
            show_estimator: false,
            alerts_expanded: persisted_prefs.alerts_expanded,
            filter,
            savings_params,
            idle_hosts_expanded: false,
            copied_feedback: false,
            trace_input,
            trace_query: String::new(),
            trace_category: TraceCategory::All,
            trace_status: TraceStatus::All,
            trace_sig: None,
            project_sort: TableSort {
                col: ProjectSortCol::BytesSaved,
                dir: SortDir::Desc,
            },
            trace_sort: TableSort {
                col: TraceSortCol::Time,
                dir: SortDir::Desc,
            },
            selected_host: None,
            selected_trace: None,
            reader,
            alerts_cleared_ms,
            snapshot,
            anim,
            anim_epoch: 1,
            chart_epoch: 1,
            tab_epoch: 0,
            prefs_path,
            persisted_prefs,
            focus_handle,
        };
        app.start_kpi_anim(cx);
        app.start_live_poller(cx);
        app
    }

    fn save_current_prefs(&self) {
        save_prefs(&self.prefs_path, &self.persisted_prefs);
    }

    fn start_live_poller(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(1500))
                    .await;
                let ok = this.update(cx, |app, cx| {
                    if app.live_state != LiveState::Live {
                        return;
                    }
                    match app.reader.poll() {
                        PollOutcome::Unchanged => {}
                        PollOutcome::Appended(_) => {
                            app.recompute_with(RecomputeMode::SilentLive, cx);
                        }
                        PollOutcome::Reloaded => {
                            app.selected_trace = None;
                            app.recompute_with(RecomputeMode::SilentLive, cx);
                        }
                    }
                });
                if ok.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn start_kpi_anim(&mut self, cx: &mut Context<Self>) {
        self.anim_epoch = self.anim_epoch.wrapping_add(1);
        let epoch = self.anim_epoch;
        cx.spawn(async move |this, cx| {
            let start = Instant::now();
            let dur = Duration::from_millis(420);
            loop {
                let t = (start.elapsed().as_secs_f64() / dur.as_secs_f64()).min(1.0);
                let done = this.update(cx, |app, cx| {
                    if app.anim_epoch != epoch {
                        return true;
                    }
                    app.anim.apply_progress(t);
                    cx.notify();
                    t >= 1.0
                });
                match done {
                    Ok(true) | Err(_) => break,
                    Ok(false) => {
                        cx.background_executor()
                            .timer(Duration::from_millis(16))
                            .await;
                    }
                }
            }
        })
        .detach();
    }

    pub fn toggle_estimator(&mut self, cx: &mut Context<Self>) {
        self.show_estimator = !self.show_estimator;
        cx.notify();
    }

    pub fn recompute(&mut self, cx: &mut Context<Self>) {
        self.recompute_with(RecomputeMode::Interactive, cx);
    }

    pub fn recompute_with(&mut self, mode: RecomputeMode, cx: &mut Context<Self>) {
        self.snapshot = aggregate_snapshot(
            self.reader.events(),
            &self.filter,
            &self.savings_params,
            self.alerts_cleared_ms,
            now_unix_ms(),
        );
        match mode {
            RecomputeMode::Interactive => {
                self.anim.set_target(&self.snapshot);
                self.chart_epoch = self.chart_epoch.wrapping_add(1);
                self.start_kpi_anim(cx);
            }
            RecomputeMode::SilentLive => {
                self.anim.snap_to(&self.snapshot);
            }
            RecomputeMode::SilentParams => {
                self.anim.set_target(&self.snapshot);
                self.start_kpi_anim(cx);
            }
        }
        cx.notify();
    }

    pub fn set_window(&mut self, win: TimeWindow, cx: &mut Context<Self>) {
        self.filter.window = win;
        self.filter.drill_date = None;
        self.persisted_prefs.window = win;
        self.save_current_prefs();
        self.recompute(cx);
    }

    pub fn set_chart_kind(&mut self, kind: ChartKind, cx: &mut Context<Self>) {
        if self.chart_kind != kind {
            self.chart_kind = kind;
            self.persisted_prefs.chart_kind = kind;
            self.save_current_prefs();
            self.chart_epoch = self.chart_epoch.wrapping_add(1);
            cx.notify();
        }
    }

    pub fn toggle_inspector(&mut self, cx: &mut Context<Self>) {
        self.show_inspector = !self.show_inspector;
        self.persisted_prefs.show_inspector = self.show_inspector;
        self.save_current_prefs();
        cx.notify();
    }

    pub fn toggle_alerts_expanded(&mut self, cx: &mut Context<Self>) {
        self.alerts_expanded = !self.alerts_expanded;
        self.persisted_prefs.alerts_expanded = self.alerts_expanded;
        self.save_current_prefs();
        cx.notify();
    }

    pub fn update_savings_params(
        &mut self,
        f: impl FnOnce(&mut SavingsParams),
        cx: &mut Context<Self>,
    ) {
        f(&mut self.savings_params);
        self.persisted_prefs.savings_params = self.savings_params;
        self.save_current_prefs();
        self.recompute_with(RecomputeMode::SilentParams, cx);
    }

    pub fn reset_savings_params(&mut self, cx: &mut Context<Self>) {
        self.savings_params = SavingsParams::default();
        self.persisted_prefs.savings_params = self.savings_params;
        self.save_current_prefs();
        self.recompute_with(RecomputeMode::SilentParams, cx);
    }

    pub fn select_perf_metric(&mut self, metric: PerfMetric, cx: &mut Context<Self>) {
        self.set_active_tab(ActiveTab::Performance);
        if self.perf_metric != metric {
            self.perf_metric = metric;
            self.chart_epoch = self.chart_epoch.wrapping_add(1);
        }
        cx.notify();
    }

    pub fn toggle_live(&mut self, cx: &mut Context<Self>) {
        self.live_state = match self.live_state {
            LiveState::Live => LiveState::Paused,
            LiveState::Paused => LiveState::Live,
        };
        cx.notify();
    }

    pub fn force_refresh(&mut self, cx: &mut Context<Self>) {
        self.reader.force_reload();
        self.alerts_cleared_ms = self.reader.read_alerts_cleared_ms();
        self.selected_trace = None;
        self.recompute(cx);
    }

    pub fn toggle_theme(&mut self, cx: &mut Context<Self>) {
        self.theme = self.theme.toggle();
        self.persisted_prefs.theme = self.theme;
        self.save_current_prefs();
        apply_theme(self.theme, cx);
        cx.notify();
    }

    pub fn cycle_lang(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.lang = self.lang.next();
        self.persisted_prefs.lang = self.lang;
        self.save_current_prefs();
        let placeholder = Copy::search_placeholder(self.lang);
        self.trace_input.update(cx, |state, cx| {
            state.set_placeholder(placeholder, window, cx);
        });
        cx.notify();
    }

    pub fn toggle_client_filter(&mut self, cid: String, cx: &mut Context<Self>) {
        if self.filter.client.as_deref() == Some(cid.as_str()) {
            self.filter.client = None;
        } else {
            self.filter.client = Some(cid);
        }
        self.recompute(cx);
    }

    pub fn toggle_project_filter(&mut self, proj: String, cx: &mut Context<Self>) {
        if self.filter.project.as_deref() == Some(proj.as_str()) {
            self.filter.project = None;
        } else {
            self.filter.project = Some(proj);
        }
        self.recompute(cx);
    }

    pub fn jump_project_traces(
        &mut self,
        proj: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.filter.project = Some(proj);
        self.trace_sig = None;
        self.trace_query.clear();
        self.trace_input.update(cx, |state, cx| {
            state.set_value("", window, cx);
        });
        self.trace_status = TraceStatus::All;
        self.trace_category = TraceCategory::All;
        self.selected_trace = None;
        self.set_active_tab(ActiveTab::Diagnostics);
        self.recompute(cx);
    }

    pub fn clear_all_filters(&mut self, cx: &mut Context<Self>) {
        self.filter.client = None;
        self.filter.project = None;
        self.filter.drill_date = None;
        self.trace_sig = None;
        self.trace_status = TraceStatus::All;
        self.trace_category = TraceCategory::All;
        self.recompute(cx);
    }

    pub fn copy_text(&self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        window.push_notification(Copy::copied(self.lang), cx);
    }

    pub fn copy_markdown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let md = format_markdown_summary(&self.snapshot);
        cx.write_to_clipboard(ClipboardItem::new_string(md));
        self.copied_feedback = true;
        window.push_notification(Copy::copied(self.lang), cx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            if let Err(err) = this.update(cx, |app, cx| {
                app.copied_feedback = false;
                cx.notify();
            }) {
                eprintln!("copy feedback timer skipped: {err}");
            }
        })
        .detach();
    }

    pub fn clear_alerts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.reader.clear_alerts_now() {
            Ok(ts) => {
                self.alerts_cleared_ms = ts;
                self.recompute_with(RecomputeMode::SilentParams, cx);
                window.push_notification(Copy::alerts_cleared(self.lang), cx);
            }
            Err(err) => {
                eprintln!("failed to clear alerts: {err}");
            }
        }
    }

    pub fn drill_alert(&mut self, kind: &AlertKind, window: &mut Window, cx: &mut Context<Self>) {
        match kind {
            AlertKind::FailureLoop {
                client,
                project,
                sig_prefix,
                ..
            } => {
                self.filter.client = Some(client.as_str().to_owned());
                self.filter.project = Some(project.as_str().to_owned());
                self.trace_category = TraceCategory::All;
                self.trace_query.clear();
                self.trace_input.update(cx, |state, cx| {
                    state.set_value("", window, cx);
                });
                self.trace_status = TraceStatus::Issues;
                self.trace_sig = Some(sig_prefix.as_str().to_owned());
                self.selected_trace = None;
                self.set_active_tab(ActiveTab::Diagnostics);
                self.recompute(cx);
            }
            AlertKind::HostSpillRisk { is_antigravity, .. } => {
                self.filter.client = is_antigravity.then(|| "antigravity".to_owned());
                self.trace_category = TraceCategory::All;
                self.trace_query.clear();
                self.trace_input.update(cx, |state, cx| {
                    state.set_value("", window, cx);
                });
                self.trace_sig = None;
                self.trace_status = TraceStatus::Spills;
                self.selected_trace = None;
                self.set_active_tab(ActiveTab::Diagnostics);
                self.recompute(cx);
            }
            AlertKind::ExternalDrag { top_op, .. } => {
                let op = top_op.as_str().to_owned();
                self.trace_category = TraceCategory::All;
                self.trace_status = TraceStatus::All;
                self.trace_sig = None;
                self.trace_query = op.as_str().to_owned();
                self.trace_input.update(cx, |state, cx| {
                    state.set_value(op, window, cx);
                });
                self.selected_trace = None;
                self.set_active_tab(ActiveTab::Diagnostics);
                cx.notify();
            }
            AlertKind::ConfiguredIdle { .. } => {
                self.idle_hosts_expanded = true;
                self.set_active_tab(ActiveTab::Overview);
                cx.notify();
            }
        }
    }

    pub fn focus_trace_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_active_tab(ActiveTab::Diagnostics);
        self.trace_input.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let mods = &event.keystroke.modifiers;
        let key = event.keystroke.key.as_str();
        if mods.control && !mods.alt {
            match key {
                "f" => self.focus_trace_search(window, cx),
                "1" => self.select_tab(ActiveTab::Overview, cx),
                "2" => self.select_tab(ActiveTab::Performance, cx),
                "3" => self.select_tab(ActiveTab::Projects, cx),
                "4" => self.select_tab(ActiveTab::Diagnostics, cx),
                "tab" => {
                    let next = if mods.shift {
                        self.active_tab.prev()
                    } else {
                        self.active_tab.next()
                    };
                    self.select_tab(next, cx);
                }
                _ => {}
            }
            return;
        }
        if mods.control || mods.alt || mods.platform {
            return;
        }
        if self.trace_input.focus_handle(cx).is_focused(window) {
            if key == "escape" {
                self.focus_handle.focus(window, cx);
            }
            return;
        }
        match key {
            "1" => self.select_tab(ActiveTab::Overview, cx),
            "2" => self.select_tab(ActiveTab::Performance, cx),
            "3" => self.select_tab(ActiveTab::Projects, cx),
            "4" => self.select_tab(ActiveTab::Diagnostics, cx),
            "p" => self.toggle_live(cx),
            "r" => self.force_refresh(cx),
            "t" => self.toggle_theme(cx),
            "l" => self.cycle_lang(window, cx),
            "e" => self.toggle_estimator(cx),
            "i" => self.toggle_inspector(cx),
            "escape" => self.handle_escape(cx),
            _ => {}
        }
    }

    fn handle_escape(&mut self, cx: &mut Context<Self>) {
        if self.show_estimator {
            self.toggle_estimator(cx);
            return;
        }
        match self.active_tab {
            ActiveTab::Overview if self.selected_host.is_some() => {
                self.selected_host = None;
                cx.notify();
            }
            ActiveTab::Diagnostics if self.selected_trace.is_some() => {
                self.selected_trace = None;
                cx.notify();
            }
            _ if self.filter.drill_date.is_some() => {
                self.filter.drill_date = None;
                self.recompute(cx);
            }
            _ => {}
        }
    }

    pub fn set_active_tab(&mut self, tab: ActiveTab) {
        if self.active_tab != tab {
            self.active_tab = tab;
            self.tab_epoch = self.tab_epoch.wrapping_add(1);
        }
    }

    pub fn select_tab(&mut self, tab: ActiveTab, cx: &mut Context<Self>) {
        if self.active_tab != tab {
            self.set_active_tab(tab);
            cx.notify();
        }
    }
}

impl Render for DashboardApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(self.theme);

        let body = match self.active_tab {
            ActiveTab::Overview => overview::render_overview_view(self, window, cx),
            ActiveTab::Performance => performance::render_performance_view(self, window, cx),
            ActiveTab::Projects => projects::render_projects_view(self, cx),
            ActiveTab::Diagnostics => diagnostics::render_diagnostics_view(self, window, cx),
        };
        let animated_body = if self.tab_epoch > 0 && !cx.reduce_motion() {
            div()
                .size_full()
                .relative()
                .child(body)
                .with_animation(
                    ElementId::NamedInteger("tab-page-enter".into(), self.tab_epoch),
                    Animation::new(Duration::from_millis(180)).with_easing(ease_out_cubic),
                    |el, delta| el.opacity(delta).top(px(6.0 * (1.0 - delta))),
                )
                .into_any_element()
        } else {
            body.into_any_element()
        };

        let filter_bar = chrome::render_filter_bar(self, cx);
        let has_filters = filter_bar.is_some();

        div()
            .size_full()
            .bg(p.bg)
            .text_color(p.fg)
            .font_features(tnum())
            .flex()
            .flex_col()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .child(chrome::render_title_bar(self, window, cx))
            .child(chrome::render_nav_bar(self, window, cx))
            .child(
                Collapsible::new()
                    .open(self.show_estimator)
                    .motion_id("estimator-drawer")
                    .content(estimator::render_estimator_drawer(self, cx)),
            )
            .child(
                Collapsible::new()
                    .open(has_filters)
                    .motion_id("global-filter-bar")
                    .content(filter_bar.unwrap_or_else(div)),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(animated_body),
            )
            .child(chrome::render_status_bar(self, cx))
    }
}
