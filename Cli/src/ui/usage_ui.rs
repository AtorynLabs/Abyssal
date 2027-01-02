//! Live interactive TTY monitor for `abyss -usage all [period]`.
//!
//! One screen, 1-second live refresh from SQLite via the Engine:
//! - Pinned role summary (`Orchestrator`, `Sub-Agents`, `Auxiliary`, `Combined`)
//! - Tabs (`Sessions`, `Projects`, `Models`) with a `/session`-style search box
//! - Standard Abyssal navigation (`❯` chevron, `ui.scroll_margin` auto-scroll)
//! - Mouse clicks, drag-to-copy (release copies), wheel scrolling
//! - Drill-down (`Enter` or click on a selected session) into live session detail

use std::io::Write;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use abyssalengine::proto::Command;
use abyssalengine::store::usage::{
    ActiveSessionRow, GlobalUsageReport, ModelUsageRow, Period, ProjectUsageRow,
    SessionUsageReport, SessionUsageRow,
};
use serde::{Deserialize, Serialize};

use crate::driver::Driver;
use crate::report;

use super::ansi::{self, ACCENT, BOLD, FAINT, MUTED, OK, RESET, RULE, TEXT};
use super::cli_ui;
use super::editing::{self, Options};
use super::editor::Projection;
use super::input::{self, Click, Key, Mouse};
use super::selection::{Point, Row, Selection};
use super::term::Term;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Sessions,
    Projects,
    Models,
    Active,
}

impl Tab {
    fn next(self) -> Self {
        match self {
            Tab::Sessions => Tab::Projects,
            Tab::Projects => Tab::Models,
            Tab::Models => Tab::Active,
            Tab::Active => Tab::Sessions,
        }
    }

    fn prev(self) -> Self {
        match self {
            Tab::Sessions => Tab::Active,
            Tab::Projects => Tab::Sessions,
            Tab::Models => Tab::Projects,
            Tab::Active => Tab::Models,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    Search,
    Row(usize),
}

enum ViewMode {
    Monitor,
    SessionDetail {
        session_id: i64,
        scroll: usize,
        prev_tab: Tab,
        prev_selected: usize,
        prev_scroll: usize,
    },
}

fn tab_name(tab: Tab) -> &'static str {
    match tab {
        Tab::Sessions => "sessions",
        Tab::Projects => "projects",
        Tab::Models => "models",
        Tab::Active => "active",
    }
}

fn tab_from_name(name: &str) -> Option<Tab> {
    match name {
        "sessions" => Some(Tab::Sessions),
        "projects" => Some(Tab::Projects),
        "models" => Some(Tab::Models),
        "active" => Some(Tab::Active),
        _ => None,
    }
}

const USAGE_HANDOVER_ENV: &str = "ABYSSAL_USAGE_HANDOVER";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct UsageHandoverState {
    #[serde(default)]
    period: Option<String>,
    #[serde(default)]
    tab: Option<String>,
    #[serde(default)]
    search: Option<String>,
    #[serde(default)]
    selected: Option<usize>,
    #[serde(default)]
    scroll: Option<usize>,
    #[serde(default)]
    detail: Option<i64>,
    #[serde(default)]
    detail_scroll: Option<usize>,
}

fn take_usage_handover() -> Option<UsageHandoverState> {
    let raw = std::env::var(USAGE_HANDOVER_ENV).ok()?;
    std::env::remove_var(USAGE_HANDOVER_ENV);
    serde_json::from_str(&raw).ok()
}

fn fetch_global(d: &mut Driver, period: Period) -> Result<GlobalUsageReport, String> {
    let val = d.call(|id| Command::UsageGlobal {
        id,
        period: Some(period.as_str().to_string()),
    })?;
    serde_json::from_value(val).map_err(|e| format!("failed to parse usage report: {e}"))
}

fn fetch_session(d: &mut Driver, session: i64) -> Result<SessionUsageReport, String> {
    let val = d.call(|id| Command::UsageSession { id, session })?;
    serde_json::from_value(val).map_err(|e| format!("failed to parse session usage: {e}"))
}

fn render_hint_bar(items: &[(&str, String)], cols: usize) -> String {
    let mut out = String::from("  ");
    let mut vis = 2usize;
    let mut first = true;
    for (key, desc) in items {
        let sep_w = if first { 0 } else { 5 }; // "  ·  "
        let item_w = key.chars().count() + 1 + desc.chars().count();
        if vis + sep_w + item_w > cols {
            break;
        }
        if !first {
            out.push_str(&format!("  {FAINT}·{RESET}  "));
            vis += 5;
        }
        out.push_str(&format!("{ACCENT}{key}{RESET} {MUTED}{desc}{RESET}"));
        vis += item_w;
        first = false;
    }
    out
}

fn cost_plain(spend: f64, calls: u64, priced: u64, unpriced: u64) -> String {
    if spend > 0.0 {
        format!("${spend:.4}")
    } else if unpriced > 0 {
        "unpriced".into()
    } else if calls > 0 && priced > 0 {
        "free".into()
    } else {
        "-".into()
    }
}

fn tok_plain(n: u64) -> String {
    crate::ui::draw::format_tokens(n)
}

fn matches_query(q: &str, fields: &[String]) -> bool {
    if q.is_empty() {
        return true;
    }
    fields.iter().any(|f| f.to_lowercase().contains(q))
}

const SCROLL_EDGE_ENTRIES: usize = 8;

fn adjust_scroll(selected: usize, scroll: &mut usize, cap: usize, total: usize) {
    if cap == 0 || total <= cap {
        *scroll = 0;
        return;
    }
    let max_scroll = total - cap;
    let m = SCROLL_EDGE_ENTRIES.min(cap.saturating_sub(1) / 2);
    if selected >= *scroll + cap.saturating_sub(m) {
        let target = (selected + m + 1).saturating_sub(cap);
        *scroll = target.min(max_scroll);
    }
    if selected < *scroll + m {
        *scroll = selected.saturating_sub(m);
    }
    *scroll = (*scroll).min(max_scroll);
}

struct State {
    period: Period,
    global: GlobalUsageReport,
    session: Option<SessionUsageReport>,
    mode: ViewMode,
    tab: Tab,
    selected: usize,
    scroll: usize,
    search: String,
    search_cursor: usize,
    search_editor: editing::State,
    search_focused: bool,
    fsessions: Vec<usize>,
    fprojects: Vec<usize>,
    fmodels: Vec<usize>,
    factive: Vec<usize>,
    selection: Option<Selection>,
    selection_rows: Vec<Row>,
    selection_cancelled: bool,
    selection_size: Option<(u16, u16)>,
    hit_rows: Vec<Option<Hit>>,
    tab_spans: Vec<(u16, u16, u16, Tab)>,
    prev_frame: Vec<String>,
    caret: Option<(u16, u16)>,
    search_row: Option<(u16, super::editor::Row)>,
    last_click: Option<(Instant, Hit)>,
    refreshed: bool,
    period_refresh_at: Option<Instant>,
    reports: Vec<(Period, GlobalUsageReport)>,
}

const PERIOD_DEBOUNCE: Duration = Duration::from_millis(250);

impl State {
    #[cfg(test)]
    fn new(global: GlobalUsageReport, period: Period) -> Self {
        let reports = vec![(period, global.clone())];
        Self::with_reports(global, period, reports)
    }

    fn with_reports(
        global: GlobalUsageReport,
        period: Period,
        mut reports: Vec<(Period, GlobalUsageReport)>,
    ) -> Self {
        if !reports.iter().any(|(p, _)| *p == period) {
            reports.push((period, global.clone()));
        }
        let mut st = Self {
            period,
            global,
            session: None,
            mode: ViewMode::Monitor,
            tab: Tab::Sessions,
            selected: 0,
            scroll: 0,
            search: String::new(),
            search_cursor: 0,
            search_editor: editing::State::default(),
            search_focused: false,
            fsessions: Vec::new(),
            fprojects: Vec::new(),
            fmodels: Vec::new(),
            factive: Vec::new(),
            selection: None,
            selection_rows: Vec::new(),
            selection_cancelled: false,
            selection_size: None,
            hit_rows: Vec::new(),
            tab_spans: Vec::new(),
            prev_frame: Vec::new(),
            caret: None,
            search_row: None,
            last_click: None,
            refreshed: false,
            period_refresh_at: None,
            reports,
        };
        st.refilter();
        st
    }

    fn refilter(&mut self) {
        let q = self.search.trim().to_lowercase();
        if q.is_empty() {
            self.fsessions = (0..self.global.sessions.len()).collect();
            self.fprojects = (0..self.global.projects.len()).collect();
            self.fmodels = (0..self.global.models.len()).collect();
            self.factive = (0..self.global.active_sessions.len()).collect();
            return;
        }
        self.fsessions = self
            .global
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                let fields = vec![
                    format!("#{}", s.session_id),
                    s.project.clone(),
                    report::shorten_home_path(&s.project),
                    s.title.clone(),
                    s.calls.to_string(),
                    tok_plain(s.tok_in),
                    s.tok_in.to_string(),
                    tok_plain(s.tok_out),
                    s.tok_out.to_string(),
                    tok_plain(s.cache_in),
                    s.cache_in.to_string(),
                    tok_plain(s.cache_write),
                    s.cache_write.to_string(),
                    cost_plain(s.spend, s.calls, s.priced_calls, s.unpriced_calls),
                    format!("{:.4}", s.spend),
                    if s.active {
                        "active".into()
                    } else {
                        String::new()
                    },
                ];
                matches_query(&q, &fields)
            })
            .map(|(i, _)| i)
            .collect();
        self.fprojects = self
            .global
            .projects
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                let fields = vec![
                    p.project.clone(),
                    report::shorten_home_path(&p.project),
                    p.sessions.to_string(),
                    p.calls.to_string(),
                    tok_plain(p.tok_in),
                    p.tok_in.to_string(),
                    tok_plain(p.tok_out),
                    p.tok_out.to_string(),
                    tok_plain(p.cache_in),
                    p.cache_in.to_string(),
                    tok_plain(p.cache_write),
                    p.cache_write.to_string(),
                    cost_plain(p.spend, p.calls, p.priced_calls, p.unpriced_calls),
                    format!("{:.4}", p.spend),
                    if p.active {
                        "active".into()
                    } else {
                        String::new()
                    },
                ];
                matches_query(&q, &fields)
            })
            .map(|(i, _)| i)
            .collect();
        self.fmodels = self
            .global
            .models
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                let fields = vec![
                    m.role.clone(),
                    report::role_display_name(&m.role),
                    m.provider.clone(),
                    m.model.clone(),
                    report::model_display(&m.provider, &m.model),
                    m.calls.to_string(),
                    tok_plain(m.tok_in),
                    m.tok_in.to_string(),
                    tok_plain(m.tok_out),
                    m.tok_out.to_string(),
                    tok_plain(m.cache_in),
                    m.cache_in.to_string(),
                    tok_plain(m.cache_write),
                    m.cache_write.to_string(),
                    cost_plain(m.spend, m.calls, m.priced_calls, m.unpriced_calls),
                    format!("{:.4}", m.spend),
                    if m.active {
                        "active".into()
                    } else {
                        String::new()
                    },
                ];
                matches_query(&q, &fields)
            })
            .map(|(i, _)| i)
            .collect();
        self.factive = self
            .global
            .active_sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                let fields = vec![
                    format!("#{}", s.session_id),
                    s.project.clone(),
                    report::shorten_home_path(&s.project),
                    s.title.clone(),
                    s.provider.clone(),
                    s.model.clone(),
                    report::model_display(&s.provider, &s.model),
                    "active".to_string(),
                ];
                matches_query(&q, &fields)
            })
            .map(|(i, _)| i)
            .collect();
    }

    fn filtered_len(&self) -> usize {
        match self.tab {
            Tab::Sessions => self.fsessions.len(),
            Tab::Projects => self.fprojects.len(),
            Tab::Models => self.fmodels.len(),
            Tab::Active => self.factive.len(),
        }
    }

    fn refresh(&mut self, d: &mut Driver) {
        self.refreshed = false;
        match &self.mode {
            ViewMode::Monitor => {
                if let Ok(fresh) = fetch_global(d, self.period) {
                    self.store_report(self.period, &fresh);
                    self.global = fresh;
                    self.refilter();
                    self.selected = self.selected.min(self.filtered_len().saturating_sub(1));
                    self.refreshed = true;
                }
            }
            ViewMode::SessionDetail { session_id, .. } => {
                if let Ok(fresh) = fetch_session(d, *session_id) {
                    self.session = Some(fresh);
                    self.refreshed = true;
                }
            }
        }
    }

    fn store_report(&mut self, period: Period, rep: &GlobalUsageReport) {
        if let Some(slot) = self.reports.iter_mut().find(|(p, _)| *p == period) {
            slot.1 = rep.clone();
        } else {
            self.reports.push((period, rep.clone()));
        }
    }

    fn apply_cached_period(&mut self) -> bool {
        let Some((_, rep)) = self.reports.iter().find(|(p, _)| *p == self.period) else {
            return false;
        };
        self.global = rep.clone();
        self.refilter();
        self.selected = self.selected.min(self.filtered_len().saturating_sub(1));
        true
    }

    fn handover_snapshot(&self) -> UsageHandoverState {
        let (detail, detail_scroll) = match &self.mode {
            ViewMode::SessionDetail {
                session_id, scroll, ..
            } => (Some(*session_id), Some(*scroll)),
            ViewMode::Monitor => (None, None),
        };
        UsageHandoverState {
            period: Some(self.period.as_str().to_string()),
            tab: Some(tab_name(self.tab).to_string()),
            search: Some(self.search.clone()),
            selected: Some(self.selected),
            scroll: Some(self.scroll),
            detail,
            detail_scroll,
        }
    }

    fn restore_handover(&mut self, state: &UsageHandoverState) {
        if let Some(tab) = state.tab.as_deref().and_then(tab_from_name) {
            self.tab = tab;
        }
        if let Some(search) = &state.search {
            self.search = search.clone();
            self.search_cursor = self.search.len();
            self.refilter();
        }
        if let Some(selected) = state.selected {
            self.selected = selected.min(self.filtered_len().saturating_sub(1));
        }
        if let Some(scroll) = state.scroll {
            self.scroll = scroll;
        }
    }

    fn switch_tab(&mut self, tab: Tab) {
        self.tab = tab;
        self.selected = 0;
        self.scroll = 0;
    }

    fn move_selection(&mut self, delta: isize) {
        let len = self.filtered_len();
        if len == 0 {
            self.selected = 0;
            self.scroll = 0;
            return;
        }
        if delta < 0 {
            self.selected = self.selected.saturating_sub(delta.unsigned_abs());
        } else {
            self.selected = (self.selected + delta as usize).min(len - 1);
        }
    }

    fn open_selected_session(&mut self, d: &mut Driver) {
        let sid = match self.tab {
            Tab::Sessions => {
                let Some(&idx) = self.fsessions.get(self.selected) else {
                    return;
                };
                let Some(sess) = self.global.sessions.get(idx) else {
                    return;
                };
                sess.session_id
            }
            Tab::Active => {
                let Some(&idx) = self.factive.get(self.selected) else {
                    return;
                };
                let Some(sess) = self.global.active_sessions.get(idx) else {
                    return;
                };
                sess.session_id
            }
            _ => return,
        };
        if let Ok(detail) = fetch_session(d, sid) {
            self.session = Some(detail);
            self.mode = ViewMode::SessionDetail {
                session_id: sid,
                scroll: 0,
                prev_tab: self.tab,
                prev_selected: self.selected,
                prev_scroll: self.scroll,
            };
            self.selection = None;
            self.search_focused = false;
            self.caret = None;
        }
    }

    fn back_to_monitor(&mut self) {
        if let ViewMode::SessionDetail {
            prev_tab,
            prev_selected,
            prev_scroll,
            ..
        } = self.mode
        {
            self.session = None;
            self.mode = ViewMode::Monitor;
            self.tab = prev_tab;
            self.selected = prev_selected;
            self.scroll = prev_scroll;
            self.selection = None;
            self.caret = None;
        }
    }

    fn handle_click(&mut self, row: u16, col: u16, d: &mut Driver) {
        for &(r, start, end, tab) in &self.tab_spans {
            if row == r && col >= start && col < end {
                self.search_focused = false;
                self.caret = None;
                self.switch_tab(tab);
                return;
            }
        }
        if let Some((r, geometry)) = &self.search_row {
            if row == *r {
                let at = geometry.caret_at(col);
                self.search_focused = true;
                self.search_editor
                    .place(&self.search, &mut self.search_cursor, at);
                return;
            }
        }
        let Some(hit) = self
            .hit_rows
            .get(row.saturating_sub(1) as usize)
            .copied()
            .flatten()
        else {
            return;
        };
        match hit {
            Hit::Search => {
                self.search_focused = true;
                self.search_cursor = self.search.len();
            }
            Hit::Row(idx) => {
                self.search_focused = false;
                self.caret = None;
                let now = Instant::now();
                let double = self.last_click.is_some_and(|(at, last)| {
                    last == Hit::Row(idx)
                        && now.saturating_duration_since(at) < Duration::from_millis(400)
                });
                self.last_click = Some((now, Hit::Row(idx)));
                if double && self.mode_is_monitor() && self.tab == Tab::Sessions {
                    self.selected = idx;
                    self.open_selected_session(d);
                } else {
                    // Single click selects; Enter (or double click) opens detail.
                    self.selected = idx;
                }
            }
        }
    }

    fn mode_is_monitor(&self) -> bool {
        matches!(self.mode, ViewMode::Monitor)
    }

    fn on_mouse(&mut self, m: Mouse, rows: usize, cols: usize, d: &mut Driver) -> bool {
        if self
            .selection_size
            .is_some_and(|size| size != (rows as u16, cols as u16))
        {
            self.selection_cancelled |= self.selection.take().is_some();
        }
        let point = Point {
            row: m.row,
            col: m.col,
        };
        match m.kind {
            Click::Press => {
                self.selection_cancelled = false;
                self.selection = Some(Selection {
                    anchor: point,
                    head: point,
                    moved: false,
                });
            }
            Click::Drag => {
                if let Some(selection) = &mut self.selection {
                    selection.head = point;
                    selection.moved |= selection.anchor != point;
                }
            }
            Click::Release => {
                if std::mem::take(&mut self.selection_cancelled) {
                    self.selection = None;
                    return false;
                }
                if let Some(mut selection) = self.selection.take() {
                    selection.head = point;
                    let jitter = !selection.moved
                        && selection.anchor.row == point.row
                        && selection.anchor.col.abs_diff(point.col) <= 1;
                    if selection.moved || (selection.anchor != point && !jitter) {
                        selection.moved = true;
                        let text = selection.selected_text(&self.selection_rows);
                        if !text.trim().is_empty() {
                            super::term::copy(&text);
                        }
                    } else {
                        self.handle_click(m.row, m.col, d);
                    }
                }
            }
            Click::WheelUp | Click::WheelDown => {
                self.selection_cancelled |= self.selection.take().is_some();
                let delta = if m.kind == Click::WheelUp {
                    -3isize
                } else {
                    3isize
                };
                match &mut self.mode {
                    ViewMode::Monitor => self.move_selection(delta),
                    ViewMode::SessionDetail { scroll, .. } => {
                        if delta < 0 {
                            *scroll = scroll.saturating_sub(3);
                        } else {
                            *scroll = scroll.saturating_add(3);
                        }
                    }
                }
            }
        }
        false
    }

    /// Returns true when the monitor should quit.
    fn on_key(&mut self, key: Key, d: &mut Driver, rows: usize, cols: usize) -> bool {
        if let Key::Mouse(m) = key {
            return self.on_mouse(m, rows, cols, d);
        }
        self.selection_cancelled |= self.selection.take().is_some();

        if self.search_focused {
            match key {
                Key::Esc => {
                    if !self.search.is_empty() {
                        self.search.clear();
                        self.search_cursor = 0;
                        self.search_editor.reset();
                        self.refilter();
                        self.selected = 0;
                        self.scroll = 0;
                    } else {
                        self.search_focused = false;
                        self.caret = None;
                    }
                    return false;
                }
                Key::Enter | Key::NewLine => {
                    self.search_focused = false;
                    self.caret = None;
                    return false;
                }
                Key::Tab => {
                    self.switch_tab(self.tab.next());
                    return false;
                }
                Key::ShiftTab => {
                    self.switch_tab(self.tab.prev());
                    return false;
                }
                Key::Up => {
                    self.move_selection(-1);
                    return false;
                }
                Key::Down => {
                    self.move_selection(1);
                    return false;
                }
                Key::PageUp => {
                    self.move_selection(-10);
                    return false;
                }
                Key::PageDown => {
                    self.move_selection(10);
                    return false;
                }
                _ => {
                    let before = self.search.clone();
                    self.search_editor.key(
                        &mut self.search,
                        &mut self.search_cursor,
                        &key,
                        Options::single(512, 4096),
                    );
                    if before != self.search {
                        self.refilter();
                        self.selected = 0;
                        self.scroll = 0;
                    }
                    return false;
                }
            }
        }

        match key {
            Key::Char('q') | Key::Ctrl('c') | Key::Ctrl('d') => return true,
            Key::Esc => {
                if self.mode_is_monitor() {
                    return true;
                }
                self.back_to_monitor();
            }
            Key::Backspace => {
                if !self.mode_is_monitor() {
                    self.back_to_monitor();
                }
            }
            Key::Tab => {
                if self.mode_is_monitor() {
                    self.switch_tab(self.tab.next());
                }
            }
            Key::ShiftTab => {
                if self.mode_is_monitor() {
                    self.switch_tab(self.tab.prev());
                }
            }
            Key::Right => {
                if self.mode_is_monitor() {
                    self.switch_tab(self.tab.next());
                }
            }
            Key::Left => {
                if self.mode_is_monitor() {
                    self.switch_tab(self.tab.prev());
                }
            }
            Key::Char('p') => {
                if self.mode_is_monitor() {
                    self.period = self.period.next();
                    if self.apply_cached_period() {
                        // Content switches immediately from cache; only the
                        // live refresh waits for the user to stop cycling.
                        self.period_refresh_at = Some(Instant::now() + PERIOD_DEBOUNCE);
                    } else {
                        // First visit to this period: fetch right after the
                        // key batch so the content follows the label.
                        self.period_refresh_at = Some(Instant::now());
                    }
                }
            }
            Key::Up | Key::Char('k') => match &mut self.mode {
                ViewMode::Monitor => self.move_selection(-1),
                ViewMode::SessionDetail { scroll, .. } => {
                    *scroll = scroll.saturating_sub(1);
                }
            },
            Key::Down | Key::Char('j') => match &mut self.mode {
                ViewMode::Monitor => self.move_selection(1),
                ViewMode::SessionDetail { scroll, .. } => {
                    *scroll = scroll.saturating_add(1);
                }
            },
            Key::Char(c) if self.mode_is_monitor() => {
                // Typing any character that is not a monitor shortcut starts
                // searching immediately (no `/` shortcut).
                self.search_focused = true;
                self.search_cursor = self.search.len();
                self.caret = None;
                let before = self.search.clone();
                self.search_editor.key(
                    &mut self.search,
                    &mut self.search_cursor,
                    &Key::Char(c),
                    Options::single(512, 4096),
                );
                if before != self.search {
                    self.refilter();
                    self.selected = 0;
                    self.scroll = 0;
                }
            }
            Key::PageUp => match &mut self.mode {
                ViewMode::Monitor => self.move_selection(-10),
                ViewMode::SessionDetail { scroll, .. } => {
                    *scroll = scroll.saturating_sub(10);
                }
            },
            Key::PageDown => match &mut self.mode {
                ViewMode::Monitor => self.move_selection(10),
                ViewMode::SessionDetail { scroll, .. } => {
                    *scroll = scroll.saturating_add(10);
                }
            },
            Key::Home => match &mut self.mode {
                ViewMode::Monitor => {
                    self.selected = 0;
                    self.scroll = 0;
                }
                ViewMode::SessionDetail { scroll, .. } => *scroll = 0,
            },
            Key::End => match &mut self.mode {
                ViewMode::Monitor => {
                    self.selected = self.filtered_len().saturating_sub(1);
                }
                ViewMode::SessionDetail { scroll, .. } => *scroll = usize::MAX / 2,
            },
            Key::Enter if self.mode_is_monitor() => self.open_selected_session(d),
            _ => {}
        }
        false
    }

    fn paint_frame(&mut self, lines: &[String], rows: usize) {
        let mut out = String::with_capacity(rows * 160);
        out.push_str("\x1b[?2026h");
        if self.prev_frame.len() != rows {
            out.push_str("\x1b[2J");
            self.prev_frame = vec![String::new(); rows];
        }
        for i in 0..rows {
            let line = lines.get(i).map(String::as_str).unwrap_or("");
            if self.prev_frame.get(i).map(|p| p != line).unwrap_or(true) {
                out.push_str(&format!("\x1b[{};1H\x1b[K{line}", i + 1));
            }
        }
        out.push_str(RESET);
        out.push_str("\x1b[?2026l");
        if let Some((row, col)) = self.caret {
            out.push_str(&format!("\x1b[{row};{col}H\x1b[6 q\x1b[?25h"));
        } else {
            out.push_str("\x1b[?25l");
        }
        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
        self.prev_frame = lines.to_vec();
    }

    fn finalize(
        &mut self,
        mut lines: Vec<String>,
        rows: usize,
        footer: Vec<String>,
    ) -> Vec<String> {
        let body_end = rows.saturating_sub(2);
        if lines.len() > body_end {
            lines.truncate(body_end);
        }
        while lines.len() < body_end {
            lines.push(String::new());
        }
        lines.extend(footer);
        self.selection_rows = lines
            .iter()
            .map(|line| Row::from(ansi::plain(line)))
            .collect();
        if let Some(selection) = self.selection.filter(|s| s.moved) {
            for (at, line) in lines.iter_mut().enumerate() {
                for range in selection.columns(&self.selection_rows, at) {
                    *line = ansi::select(line, range.start, range.end);
                }
            }
        }
        lines
    }

    fn render_monitor(&mut self, rows: usize, cols: usize) -> Vec<String> {
        self.hit_rows.clear();
        self.tab_spans.clear();
        self.caret = None;
        self.search_row = None;
        let w = cli_ui::inner_width(cols);
        let mut out: Vec<String> = Vec::with_capacity(rows);
        let mut hits: Vec<Option<Hit>> = Vec::with_capacity(rows);
        let push =
            |out: &mut Vec<String>, hits: &mut Vec<Option<Hit>>, line: String, hit: Option<Hit>| {
                out.push(line);
                hits.push(hit);
            };

        // Top bar: title + scope left, live indicator right.
        let left_plain = format!(
            "All Sessions · Usage  period: {} · {} sessions · {} projects",
            self.period.as_str(),
            self.global.sessions_count,
            self.global.projects_count
        );
        let right_plain = "● live (1s)";
        let left_styled = format!(
            "  {ACCENT}{BOLD}All Sessions · Usage{RESET}  {MUTED}period: {} · {} sessions · {} projects{RESET}",
            self.period.as_str(),
            self.global.sessions_count,
            self.global.projects_count
        );
        let right_styled = format!("{OK}●{RESET} {MUTED}live (1s){RESET}");
        if left_plain.chars().count() + 2 + right_plain.chars().count() <= w {
            let gap = " ".repeat(w - left_plain.chars().count() - right_plain.chars().count());
            push(
                &mut out,
                &mut hits,
                format!("{left_styled}{gap}{right_styled}"),
                None,
            );
        } else {
            push(
                &mut out,
                &mut hits,
                format!(
                    "  {ACCENT}{BOLD}All Sessions · Usage{RESET}  {OK}●{RESET} {MUTED}live{RESET}"
                ),
                None,
            );
        }
        push(
            &mut out,
            &mut hits,
            format!("  {}", cli_ui::rule(w, true)),
            None,
        );

        // Pinned compact role table.
        let pinned = report::render_compact_global_role_table(&self.global.roles, cols, true);
        for line in pinned.lines() {
            push(&mut out, &mut hits, line.to_string(), None);
        }
        push(&mut out, &mut hits, String::new(), None);

        // Tabs on the left and the `/session`-style search box on the right.
        let counts = (
            self.fsessions.len(),
            self.fprojects.len(),
            self.fmodels.len(),
            self.factive.len(),
        );
        let tab_seg = |t: Tab, name: &str, count: usize| -> (String, String) {
            let plain = format!("{} {name} {count}", if self.tab == t { "●" } else { "○" });
            let styled = if self.tab == t {
                format!("{ACCENT}{BOLD}{plain}{RESET}")
            } else {
                format!("{MUTED}{plain}{RESET}")
            };
            (plain, styled)
        };
        let (s_plain, s_styled) = tab_seg(Tab::Sessions, "Sessions", counts.0);
        let (p_plain, p_styled) = tab_seg(Tab::Projects, "Projects", counts.1);
        let (m_plain, m_styled) = tab_seg(Tab::Models, "Models", counts.2);
        let (a_plain, a_styled) = tab_seg(Tab::Active, "Active", counts.3);
        let tabs_plain = format!("{s_plain}   {p_plain}   {m_plain}   {a_plain}");
        let tabs_styled = format!("{s_styled}   {p_styled}   {m_styled}   {a_styled}");
        let tabs_w = ansi::width(&tabs_plain);
        let (gap, right_margin) = if cols >= 2 + tabs_w + 2 + 16 + 2 {
            (2usize, 2usize)
        } else {
            (1usize, 1usize)
        };
        let box_start = 2 + tabs_w + gap;
        let box_w = cols.saturating_sub(box_start + right_margin).max(12);
        let inner_w = box_w.saturating_sub(4);
        let box_col = box_start + 1; // 1-based column of the box border
        let base_col = box_col + 4;
        let projection = Projection::single_line(&self.search);
        let (geometry, caret_col) = projection.window(
            self.search_cursor,
            inner_w.saturating_sub(3),
            base_col as usize,
        );
        let search_content = if self.search.is_empty() {
            format!("{FAINT}{}{RESET}", ansi::truncate("⌕ Search...", inner_w))
        } else {
            format!(
                "{TEXT}⌕ {}{RESET}",
                geometry.styled(
                    self.search_editor
                        .selected(&self.search, self.search_cursor)
                )
            )
        };
        let padded_search = ansi::pad(&search_content, inner_w);
        let box_rule = "─".repeat(box_w.saturating_sub(2));
        let tabs_row_1based = out.len() as u16 + 2;
        self.search_row = Some((tabs_row_1based, geometry));
        push(
            &mut out,
            &mut hits,
            format!("{}{RULE}╭{box_rule}╮{RESET}", " ".repeat(box_start)),
            Some(Hit::Search),
        );
        let mut col_cursor = 3usize; // 1-based column where the first tab starts
        for (plain, tab) in [
            (&s_plain, Tab::Sessions),
            (&p_plain, Tab::Projects),
            (&m_plain, Tab::Models),
            (&a_plain, Tab::Active),
        ] {
            let seg_w = ansi::width(plain);
            self.tab_spans.push((
                tabs_row_1based,
                col_cursor as u16,
                (col_cursor + seg_w) as u16,
                tab,
            ));
            col_cursor += seg_w + 3;
        }
        push(
            &mut out,
            &mut hits,
            format!(
                "  {tabs_styled}{}{RULE}│{RESET} {padded_search} {RULE}│{RESET}",
                " ".repeat(gap)
            ),
            Some(Hit::Search),
        );
        if self.search_focused {
            self.caret = Some((tabs_row_1based, caret_col as u16));
        }
        push(
            &mut out,
            &mut hits,
            format!("{}{RULE}╰{box_rule}╯{RESET}", " ".repeat(box_start)),
            Some(Hit::Search),
        );
        push(
            &mut out,
            &mut hits,
            format!("  {}", cli_ui::rule(w, true)),
            None,
        );

        // Body viewport.
        let total = self.filtered_len();
        if total == 0 {
            self.selected = 0;
            self.scroll = 0;
        } else {
            self.selected = self.selected.min(total - 1);
        }
        let body_cap = rows.saturating_sub(out.len() + 1 + 2).max(1);
        adjust_scroll(self.selected, &mut self.scroll, body_cap, total);
        let (hdr, body_lines) = {
            match self.tab {
                Tab::Sessions => {
                    let items: Vec<&SessionUsageRow> = self
                        .fsessions
                        .iter()
                        .filter_map(|&i| self.global.sessions.get(i))
                        .collect();
                    report::render_sessions_table_lines_refs(
                        &items,
                        cols,
                        true,
                        Some(self.selected),
                    )
                }
                Tab::Projects => {
                    let items: Vec<&ProjectUsageRow> = self
                        .fprojects
                        .iter()
                        .filter_map(|&i| self.global.projects.get(i))
                        .collect();
                    report::render_projects_table_lines_refs(
                        &items,
                        cols,
                        true,
                        Some(self.selected),
                    )
                }
                Tab::Models => {
                    let items: Vec<&ModelUsageRow> = self
                        .fmodels
                        .iter()
                        .filter_map(|&i| self.global.models.get(i))
                        .collect();
                    report::render_models_table_lines_refs(&items, cols, true, Some(self.selected))
                }
                Tab::Active => {
                    let items: Vec<&ActiveSessionRow> = self
                        .factive
                        .iter()
                        .filter_map(|&i| self.global.active_sessions.get(i))
                        .collect();
                    report::render_active_sessions_table_lines_refs(
                        &items,
                        cols,
                        true,
                        Some(self.selected),
                    )
                }
            }
        };
        push(&mut out, &mut hits, hdr, None);
        if body_lines.is_empty() {
            let msg = if !self.search.trim().is_empty() {
                format!("  {MUTED}No matching usage for `{}`.{RESET}", self.search)
            } else if self.tab == Tab::Active {
                format!("  {MUTED}No open sessions.{RESET}")
            } else {
                format!(
                    "  {MUTED}No usage recorded for period `{}`.{RESET}",
                    self.period.as_str()
                )
            };
            push(&mut out, &mut hits, msg, None);
        } else {
            for (offset, line) in body_lines
                .iter()
                .skip(self.scroll)
                .take(body_cap)
                .enumerate()
            {
                push(
                    &mut out,
                    &mut hits,
                    line.clone(),
                    Some(Hit::Row(self.scroll + offset)),
                );
            }
        }

        let total_items = body_lines.len();
        let range = if total_items == 0 {
            "0 of 0".to_string()
        } else {
            let start = self.scroll + 1;
            let end = (self.scroll + body_cap).min(total_items);
            format!("{start}–{end} of {total_items}")
        };
        let mut hint_items: Vec<(&str, String)> = vec![("↑↓", format!("scroll {range}"))];
        if matches!(self.tab, Tab::Sessions | Tab::Active) {
            hint_items.push(("enter", "inspect".to_string()));
        }
        hint_items.extend([
            ("tab", "switch".to_string()),
            ("p", "period".to_string()),
            ("type", "search".to_string()),
            ("q/esc", "quit".to_string()),
        ]);
        let footer = vec![
            format!("  {}", cli_ui::rule(w, true)),
            render_hint_bar(&hint_items, cols),
        ];
        self.hit_rows = hits;
        self.selection_size = Some((rows as u16, cols as u16));
        self.finalize(out, rows, footer)
    }

    fn render_detail(&mut self, rows: usize, cols: usize) -> Vec<String> {
        self.hit_rows.clear();
        self.tab_spans.clear();
        self.caret = None;
        self.search_row = None;
        let w = cli_ui::inner_width(cols);
        let Some(rep) = self.session.as_ref() else {
            return vec![String::new(); rows];
        };
        let rendered = report::render_usage_session_text(rep, cols, true);
        let all_lines: Vec<String> = rendered.lines().skip(1).map(|l| l.to_string()).collect();
        let session_id = rep.session_id;

        let mut out: Vec<String> = Vec::with_capacity(rows);
        let top_left = format!(
            "  {ACCENT}{BOLD}Live Detail{RESET}  {MUTED}Esc/Backspace back to monitor{RESET}"
        );
        let top_right = format!("{OK}●{RESET} {MUTED}live (1s){RESET}");
        let lp = "Live Detail  Esc/Backspace back to monitor";
        if lp.chars().count() + 2 + 11 <= w {
            let gap = " ".repeat(w - lp.chars().count() - 11);
            out.push(format!("{top_left}{gap}{top_right}"));
        } else {
            out.push(top_left);
        }
        out.push(format!("  {}", cli_ui::rule(w, true)));

        let footer_rows = 2usize;
        let body_cap = rows.saturating_sub(out.len() + footer_rows).max(1);
        let max_scroll = all_lines.len().saturating_sub(body_cap);
        if let ViewMode::SessionDetail { scroll, .. } = &mut self.mode {
            *scroll = (*scroll).min(max_scroll);
            for line in all_lines.iter().skip(*scroll).take(body_cap) {
                out.push(line.clone());
            }
        }
        let hint_items = [
            ("↑↓/wheel", "scroll".to_string()),
            ("esc/backspace", "back".to_string()),
            ("q", "quit".to_string()),
        ];
        let footer = vec![
            format!("  {}", cli_ui::rule(w, true)),
            render_hint_bar(&hint_items, cols),
        ];
        let _ = session_id;
        self.selection_size = Some((rows as u16, cols as u16));
        self.finalize(out, rows, footer)
    }
}

pub fn run_monitor(
    d: &mut Driver,
    initial_period: Period,
    early_term: Option<Term>,
) -> Result<(), String> {
    let handover = take_usage_handover();
    let initial_period = handover
        .as_ref()
        .and_then(|h| h.period.as_deref())
        .and_then(Period::parse)
        .unwrap_or(initial_period);
    let mut term = match early_term {
        Some(term) => term,
        None => {
            super::theme::init();
            super::term::guard_panics();
            super::term::enter_or_report(true)?
        }
    };
    let loading_label = if handover.is_some() {
        "Finishing update"
    } else {
        "Loading usage…"
    };
    let fetched = super::draw::run_with_loading_transition(
        Some(&term),
        loading_label,
        Duration::ZERO,
        Duration::from_millis(220),
        || {
            if handover.is_some() {
                // Let the successor paint its "Finishing update" frame before
                // the prefetch finishes on a small/empty database.
                std::thread::sleep(Duration::from_millis(80));
            }
            let first = fetch_global(d, initial_period)?;
            let mut reports = vec![(initial_period, first)];
            for period in [
                Period::Hour,
                Period::Day,
                Period::Week,
                Period::Month,
                Period::Year,
                Period::AllTime,
            ] {
                if period == initial_period {
                    continue;
                }
                if let Ok(rep) = fetch_global(d, period) {
                    reports.push((period, rep));
                }
            }
            Ok::<_, String>(reports)
        },
    );
    let reports = match fetched {
        Ok(r) => r,
        Err(e) => {
            drop(term);
            return Err(e);
        }
    };
    let global = reports
        .iter()
        .find(|(p, _)| *p == initial_period)
        .map(|(_, r)| r.clone())
        .unwrap_or_else(|| reports[0].1.clone());
    let mut state = State::with_reports(global, initial_period, reports);
    let mut detail_handover = None;
    if let Some(h) = &handover {
        state.restore_handover(h);
        if let Some(session_id) = h.detail {
            detail_handover = Some((session_id, h.detail_scroll.unwrap_or(0)));
        }
    }
    if let Some((session_id, scroll)) = detail_handover {
        if let Ok(detail) = fetch_session(d, session_id) {
            let prev_tab = state.tab;
            let prev_selected = state.selected;
            let prev_scroll = state.scroll;
            state.session = Some(detail);
            state.mode = ViewMode::SessionDetail {
                session_id,
                scroll,
                prev_tab,
                prev_selected,
                prev_scroll,
            };
        }
    }
    let (tx, rx) = mpsc::channel();
    input::spawn(tx);
    let mut last_refresh = Instant::now();
    let refresh_every = Duration::from_secs(1);
    let mut next_update_check = Instant::now() + Duration::from_secs(1);
    let mut last_input = Instant::now();
    let mut dirty = true;

    loop {
        let (r, c) = term.size();
        let rows = (r as usize).max(12);
        let cols = (c as usize).max(40);

        if dirty {
            let lines = match state.mode {
                ViewMode::Monitor => state.render_monitor(rows, cols),
                ViewMode::SessionDetail { .. } => state.render_detail(rows, cols),
            };
            state.paint_frame(&lines, rows);
            dirty = false;
        }

        let refresh_wait = refresh_every.saturating_sub(last_refresh.elapsed());
        let period_wait = state
            .period_refresh_at
            .map(|due| due.saturating_duration_since(Instant::now()))
            .unwrap_or(refresh_wait);
        let update_wait = next_update_check.saturating_duration_since(Instant::now());
        let wait = refresh_wait.min(period_wait).min(update_wait);
        let first = match rx.recv_timeout(wait) {
            Ok(key) => Some(key),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let mut quit = false;
        if let Some(key) = first {
            last_input = Instant::now();
            let mut batch = vec![key];
            while batch.len() < 512 {
                match rx.try_recv() {
                    Ok(k) => batch.push(k),
                    Err(_) => break,
                }
            }
            for key in batch {
                if state.on_key(key, d, rows, cols) {
                    quit = true;
                    break;
                }
                dirty = true;
                if state.refreshed {
                    last_refresh = Instant::now();
                    state.refreshed = false;
                }
            }
        }
        if quit {
            break;
        }
        if state
            .period_refresh_at
            .is_some_and(|due| Instant::now() >= due)
        {
            state.period_refresh_at = None;
            state.refresh(d);
            last_refresh = Instant::now();
            dirty = true;
        } else if state.period_refresh_at.is_none() && last_refresh.elapsed() >= refresh_every {
            state.refresh(d);
            last_refresh = Instant::now();
            dirty = true;
        }

        let now = Instant::now();
        if now >= next_update_check && last_input.elapsed() >= Duration::from_millis(250) {
            next_update_check = now + Duration::from_secs(1);
            if let Ok(exe) = crate::build::installed() {
                if crate::build::replaced(&exe) && abyssalengine::platform::REPLACES_IN_PLACE {
                    let db_path = d.handover_db_path().map(std::path::Path::to_path_buf);
                    let readiness = crate::build::readiness(&exe, db_path.as_deref());
                    if readiness.ok {
                        let incoming = crate::build::version_of(&exe);
                        let label = super::updating_abyssal_label(
                            abyssalengine::DISPLAY_VERSION,
                            env!("ABYSSAL_GIT_COMMIT"),
                            incoming.as_ref(),
                        );
                        super::draw::run_with_loading_transition(
                            Some(&term),
                            &label,
                            Duration::ZERO,
                            Duration::from_millis(260),
                            || std::thread::sleep(Duration::from_millis(60)),
                        );
                        if let Some(parked) = input::park(Duration::from_millis(250)) {
                            let snapshot = serde_json::to_string(&state.handover_snapshot())
                                .unwrap_or_default();
                            let mut cmd = abyssalengine::platform::program_command(&exe);
                            cmd.arg("-usage").arg("all").arg(state.period.as_str());
                            if let Some(db) = db_path.as_deref() {
                                cmd.arg("-db").arg(db);
                            }
                            if d.handover_read_only() {
                                cmd.arg("-read-only");
                            }
                            cmd.env(USAGE_HANDOVER_ENV, snapshot);
                            let window = crate::handover::Window {
                                background: super::theme::current_background(),
                                ..Default::default()
                            };
                            let record = crate::handover::Handover {
                                window: Some(window),
                                ..Default::default()
                            };
                            term.hand_over();
                            let err = crate::handover::exec(record, &mut cmd);
                            drop(parked);
                            // exec failed: re-enter the terminal and keep monitoring.
                            term = super::term::enter_or_report(true)?;
                            state.prev_frame.clear();
                            dirty = true;
                            let _ = err;
                        } else {
                            dirty = true;
                        }
                    } else {
                        next_update_check = now + Duration::from_secs(30);
                        dirty = true;
                    }
                }
            }
        }
    }

    input::release(&rx);
    drop(term);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use abyssalengine::store::usage::RoleUsageRow;

    fn sample_global() -> GlobalUsageReport {
        let roles = vec![
            RoleUsageRow {
                role: "agent".into(),
                calls: 3,
                tok_in: 12_345,
                tok_out: 678,
                cache_in: 90_000,
                cache_write: 1_234,
                spend: 0.5,
                priced_calls: 3,
                unpriced_calls: 0,
                agent_count: 0,
            },
            RoleUsageRow {
                role: "sub_agent".into(),
                calls: 2,
                tok_in: 2_000,
                tok_out: 100,
                cache_in: 5_000,
                cache_write: 0,
                spend: 0.02,
                priced_calls: 2,
                unpriced_calls: 0,
                agent_count: 1,
            },
        ];
        GlobalUsageReport {
            period: "all".into(),
            sessions_count: 1,
            projects_count: 1,
            roles: roles.clone(),
            combined: RoleUsageRow {
                role: "combined".into(),
                calls: 5,
                tok_in: 14_345,
                tok_out: 778,
                cache_in: 95_000,
                cache_write: 1_234,
                spend: 0.52,
                priced_calls: 5,
                unpriced_calls: 0,
                agent_count: 0,
            },
            projects: vec![ProjectUsageRow {
                project: "/home/noire/Project/Atoryn/Studio".into(),
                sessions: 1,
                calls: 5,
                tok_in: 14_345,
                tok_out: 778,
                cache_in: 95_000,
                cache_write: 1_234,
                spend: 0.52,
                priced_calls: 5,
                unpriced_calls: 0,

                active: false,
            }],
            models: vec![ModelUsageRow {
                role: "agent".into(),
                provider: "TokenHarbor".into(),
                model: "TokenHarbor:mimo-v2.6-flash:free-with-a-very-long-name".into(),
                calls: 3,
                tok_in: 12_345,
                tok_out: 678,
                cache_in: 90_000,
                cache_write: 1_234,
                spend: 0.5,
                priced_calls: 3,
                unpriced_calls: 0,

                active: false,
            }],
            sessions: vec![SessionUsageRow {
                session_id: 994,
                project: "/home/noire/Project/Atoryn/Studio".into(),
                title: "Long session title that needs safe middle truncation".into(),
                updated_at: 1,
                calls: 5,
                tok_in: 14_345,
                tok_out: 778,
                cache_in: 95_000,
                cache_write: 1_234,
                spend: 0.52,
                priced_calls: 5,
                unpriced_calls: 0,
                active: false,
            }],
            active_count: 1,
            active_sessions: vec![ActiveSessionRow {
                session_id: 994,
                project: "/home/noire/Project/Atoryn/Studio".into(),
                title: "Long session title that needs safe middle truncation".into(),
                provider: "TokenHarbor".into(),
                model: "TokenHarbor:mimo-v2.6-flash:free-with-a-very-long-name".into(),
            }],
        }
    }

    fn sample_session() -> SessionUsageReport {
        let roles = sample_global().roles;
        SessionUsageReport {
            session_id: 994,
            project: "/home/noire/Project/Atoryn/Studio".into(),
            title: "Long session title that needs safe middle truncation".into(),
            mode: "full".into(),
            combined: roles[0].clone(),
            roles,
            orchestrator_models: vec![ModelUsageRow {
                role: "agent".into(),
                provider: "TokenHarbor".into(),
                model: "TokenHarbor:mimo-v2.6-flash:free-with-a-very-long-name".into(),
                calls: 3,
                tok_in: 12_345,
                tok_out: 678,
                cache_in: 90_000,
                cache_write: 1_234,
                spend: 0.5,
                priced_calls: 3,
                unpriced_calls: 0,

                active: false,
            }],
            sub_agent_models: Vec::new(),
            auxiliary_models: Vec::new(),
        }
    }

    #[test]
    fn monitor_frame_fits_rows_and_columns_and_uses_standard_chevron() {
        for cols in [80usize, 120] {
            let rows = 32usize;
            for tab in [Tab::Sessions, Tab::Projects, Tab::Models, Tab::Active] {
                let mut st = State::new(sample_global(), Period::AllTime);
                st.tab = tab;
                let lines = st.render_monitor(rows, cols);
                assert_eq!(lines.len(), rows, "frame must fill the terminal height");
                for line in &lines {
                    assert!(
                        ansi::width(line) <= cols,
                        "monitor overflowed {cols} cols: ({}) {line:?}",
                        ansi::width(line)
                    );
                }
                let plain = lines
                    .iter()
                    .map(|l| ansi::plain(l))
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(plain.contains("❯"), "standard chevron missing: {plain}");
                assert!(!plain.contains('▸'), "old chevron still present: {plain}");
                assert!(!plain.contains("(main only)"), "{plain}");
                assert!(!plain.contains("(all roles)"), "{plain}");
                assert!(
                    !plain.contains("refresh"),
                    "r shortcut should be gone: {plain}"
                );
                assert!(plain.contains("⌕ Search..."), "search box missing: {plain}");
            }
        }
    }

    #[test]
    fn search_filters_visible_usage_fields() {
        let mut st = State::new(sample_global(), Period::AllTime);
        st.search = "0.5".into();
        st.refilter();
        assert_eq!(st.fsessions.len(), 1);
        assert_eq!(st.fprojects.len(), 1);
        assert_eq!(st.fmodels.len(), 1);

        st.search = "no-such-value".into();
        st.refilter();
        assert_eq!(st.fsessions.len(), 0);
        assert_eq!(st.fprojects.len(), 0);
        assert_eq!(st.fmodels.len(), 0);

        st.search = "mimo-v2.6".into();
        st.refilter();
        assert_eq!(st.fmodels.len(), 1);
        assert_eq!(st.fsessions.len(), 0);
    }

    #[test]
    fn switching_to_cached_period_updates_report_immediately() {
        let mut st = State::new(sample_global(), Period::AllTime);
        let mut hour = sample_global();
        hour.period = "hour".into();
        hour.sessions_count = 0;
        hour.sessions.clear();
        st.store_report(Period::Hour, &hour);
        st.period = Period::Hour;
        assert!(st.apply_cached_period());
        assert_eq!(st.global.period, "hour");
        assert_eq!(st.global.sessions_count, 0);
        st.period = Period::Day;
        assert!(!st.apply_cached_period());
        assert_eq!(st.global.period, "hour");
    }

    #[test]
    fn cached_reports_stay_bounded_to_six_periods() {
        let mut st = State::new(sample_global(), Period::AllTime);
        let periods = [
            Period::Hour,
            Period::Day,
            Period::Week,
            Period::Month,
            Period::Year,
            Period::AllTime,
        ];
        for _ in 0..200 {
            for p in periods {
                let mut rep = sample_global();
                rep.period = p.as_str().into();
                st.store_report(p, &rep);
            }
        }
        assert_eq!(
            st.reports.len(),
            6,
            "cache must hold at most one report per period"
        );
        let mut names: Vec<&str> = st.reports.iter().map(|(p, _)| p.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 6, "period keys must stay unique");
        for _ in 0..50 {
            for p in periods {
                st.period = p;
                assert!(st.apply_cached_period());
            }
        }
        assert_eq!(
            st.reports.len(),
            6,
            "switching periods must not grow the cache"
        );
    }

    #[test]
    fn auto_scroll_keeps_scroll_margin_before_the_edge() {
        let cap = 40usize;
        let margin = SCROLL_EDGE_ENTRIES.min((cap - 1) / 2);
        assert_eq!(margin, 8, "usage monitor keeps eight entries of margin");
        let mut scroll = 0usize;
        let trigger = cap.saturating_sub(margin);
        adjust_scroll(trigger - 1, &mut scroll, cap, 200);
        assert_eq!(scroll, 0, "selection inside the margin must not scroll yet");
        adjust_scroll(trigger, &mut scroll, cap, 200);
        assert!(scroll > 0, "scroll should start before the bottom edge");
        adjust_scroll(150, &mut scroll, cap, 200);
        assert!(scroll <= 200 - cap);
        adjust_scroll(0, &mut scroll, cap, 200);
        assert_eq!(scroll, 0);
    }

    #[test]
    fn detail_frame_clamps_scroll_and_shows_full_heading() {
        let mut st = State::new(sample_global(), Period::AllTime);
        st.session = Some(sample_session());
        st.mode = ViewMode::SessionDetail {
            session_id: 994,
            scroll: usize::MAX / 2,
            prev_tab: Tab::Sessions,
            prev_selected: 0,
            prev_scroll: 0,
        };
        for cols in [80usize, 120] {
            let rows = 20usize;
            let lines = st.render_detail(rows, cols);
            assert_eq!(lines.len(), rows);
            if let ViewMode::SessionDetail { scroll, .. } = st.mode {
                assert!(
                    scroll < usize::MAX / 4,
                    "scroll must be clamped, got {scroll}"
                );
            }
            for line in &lines {
                assert!(
                    ansi::width(line) <= cols,
                    "detail overflowed {cols} cols: ({}) {line:?}",
                    ansi::width(line)
                );
            }
        }
        let mut st = State::new(sample_global(), Period::AllTime);
        st.session = Some(sample_session());
        st.mode = ViewMode::SessionDetail {
            session_id: 994,
            scroll: 0,
            prev_tab: Tab::Sessions,
            prev_selected: 0,
            prev_scroll: 0,
        };
        let plain = st
            .render_detail(24, 140)
            .iter()
            .map(|l| ansi::plain(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            plain.contains("Session #994 · ~/Project/Atoryn/Studio · Long session title"),
            "{plain}"
        );
        assert!(!plain.contains("TokIn excludes"), "{plain}");
        assert!(!plain.contains("Project      "), "{plain}");
        assert!(!plain.contains("(main only)"), "{plain}");
        assert!(!plain.contains("(compact"), "{plain}");
    }
}
