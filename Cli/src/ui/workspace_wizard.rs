//! System workspace relocation wizard, styled after the permission card:
//! one bounded rounded box with a top title, wrapped summary or terminal-style
//! folder picker (no `!` prefix, directories only), divider, and horizontal
//! action buttons. Owned by the engine, never by `ask_user_questions`.

use std::ops::Range;
use std::path::{Path, PathBuf};

use abyssalengine::{
    proto::{WorkspaceDecision, WorkspaceIssue},
    Command,
};

use super::{
    ansi::{self, ACCENT, BOLD, FAINT, MUTED, REMOVED, RESET, REVERSE, TEXT, WARN},
    draw::{self, Hit, Sink},
    editing,
    input::{Click, Key},
    App,
};
use crate::driver::Driver;

const MAX_DIR_ROWS: usize = 6;
const MAX_PATH_CHARS: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    SwitchDetected,
    EnterPath,
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Buttons,
    PathInput,
}

pub struct State {
    pub req: String,
    pub issue: WorkspaceIssue,
    pub from: String,
    pub detected: Option<String>,
    mode: Mode,
    choice: usize,
    path: String,
    cursor: usize,
    editing: editing::State,
    input_width: usize,
    dir_prefix: String,
    folders: Vec<String>,
    folder_idx: usize,
    folder_scroll: usize,
    folder_rows: Vec<(usize, String)>,
    scroll: usize,
    max_scroll: usize,
    visible: usize,
    pub card: Option<(u16, u16)>,
    answers: Vec<Vec<(Range<usize>, usize)>>,
    pub sending: Option<u64>,
    pub error: Option<String>,
}

impl State {
    pub fn new(req: String, issue: WorkspaceIssue, from: String, detected: Option<String>) -> Self {
        let initial_path = initial_seed(detected.as_deref(), &from);
        let cursor = initial_path.len();
        let mut state = Self {
            req,
            issue,
            from,
            detected,
            mode: Mode::Buttons,
            choice: 0,
            path: initial_path,
            cursor,
            editing: editing::State::default(),
            input_width: 40,
            dir_prefix: String::new(),
            folders: Vec::new(),
            folder_idx: 0,
            folder_scroll: 0,
            folder_rows: Vec::new(),
            scroll: 0,
            max_scroll: 0,
            visible: 1,
            card: None,
            answers: Vec::new(),
            sending: None,
            error: None,
        };
        state.refresh_folders();
        state
    }

    fn buttons(&self) -> Vec<(&'static str, Action, bool)> {
        match self.issue {
            WorkspaceIssue::Moved => vec![
                ("Switch workspace", Action::SwitchDetected, false),
                ("Other path", Action::EnterPath, false),
                ("Stay paused", Action::Stop, true),
            ],
            WorkspaceIssue::Missing => vec![
                ("Enter new path", Action::EnterPath, false),
                ("Stay paused", Action::Stop, true),
            ],
        }
    }

    pub fn contains(&self, row: u16) -> bool {
        self.card
            .is_some_and(|(first, last)| row >= first && row <= last)
    }

    pub fn scroll_by(&mut self, up: bool, rows: usize) {
        if self.mode == Mode::PathInput {
            let max = self.folders.len().saturating_sub(1);
            if up {
                self.folder_idx = self.folder_idx.saturating_sub(rows);
            } else {
                self.folder_idx = self.folder_idx.saturating_add(rows).min(max);
            }
            self.keep_folder_visible(MAX_DIR_ROWS);
        } else {
            self.scroll = if up {
                self.scroll.saturating_sub(rows)
            } else {
                self.scroll.saturating_add(rows).min(self.max_scroll)
            };
        }
    }

    pub fn wheel(&mut self, up: bool, multiplier: usize) {
        let rows = (super::runtime_configuration().number("ui.scroll_lines") as usize).max(1);
        self.scroll_by(up, rows.saturating_mul(multiplier));
    }

    fn refresh_folders(&mut self) {
        let sep = path_sep(&self.path);
        let expanded = expand_display_dir(&self.path);
        let (dir_to_read, prefix, query) = split_folder_query(&self.path, &expanded, sep);
        let wants_hidden = query.starts_with('.');
        let query_lower = query.to_ascii_lowercase();
        let mut names = super::keys::list_directories(&dir_to_read, wants_hidden);
        if !query_lower.is_empty() {
            names.retain(|name| name.to_ascii_lowercase().contains(&query_lower));
            names.sort_by_key(|name| {
                let lower = name.to_ascii_lowercase();
                if lower == query_lower {
                    0u8
                } else if lower.starts_with(&query_lower) {
                    1u8
                } else {
                    2u8
                }
            });
        }
        self.dir_prefix = prefix;
        self.folders = names;
        if self.folders.is_empty() {
            self.folder_idx = 0;
            self.folder_scroll = 0;
        } else {
            self.folder_idx = self.folder_idx.min(self.folders.len() - 1);
            self.keep_folder_visible(MAX_DIR_ROWS);
        }
    }

    fn keep_folder_visible(&mut self, window: usize) {
        let window = window.max(1);
        if self.folder_idx < self.folder_scroll {
            self.folder_scroll = self.folder_idx;
        } else if self.folder_idx >= self.folder_scroll.saturating_add(window) {
            self.folder_scroll = self.folder_idx.saturating_add(1).saturating_sub(window);
        }
    }

    fn complete_folder(&mut self, idx: usize) {
        let Some(name) = self.folders.get(idx).cloned() else {
            return;
        };
        let sep = path_sep(&self.path);
        let mut next = format!("{}{}{}", self.dir_prefix, name, sep);
        if next.chars().count() > MAX_PATH_CHARS {
            next = next.chars().take(MAX_PATH_CHARS).collect();
        }
        self.path = next;
        self.cursor = self.path.len();
        self.editing.reset();
        self.error = None;
        self.folder_idx = 0;
        self.folder_scroll = 0;
        self.refresh_folders();
    }

    fn open_path_input(&mut self) {
        self.mode = Mode::PathInput;
        self.error = None;
        self.refresh_folders();
    }

    fn submit_path(&mut self) -> Option<WorkspaceDecision> {
        let trimmed = self.path.trim();
        if trimmed.is_empty() {
            self.error = Some("Enter a folder path.".into());
            return None;
        }
        let expanded = expand_path(trimmed);
        if !expanded.is_dir() {
            self.error = Some(format!(
                "Folder '{}' does not exist or is not a directory.",
                expanded.display()
            ));
            return None;
        }
        self.error = None;
        Some(WorkspaceDecision::Switch {
            path: Some(expanded.to_string_lossy().into_owned()),
        })
    }

    fn activate_button(&mut self, idx: usize) -> Option<WorkspaceDecision> {
        let buttons = self.buttons();
        let (_, action, _) = *buttons.get(idx.min(buttons.len().saturating_sub(1)))?;
        match action {
            Action::SwitchDetected => {
                self.error = None;
                Some(WorkspaceDecision::Switch { path: None })
            }
            Action::EnterPath => {
                self.open_path_input();
                None
            }
            Action::Stop => {
                self.error = None;
                Some(WorkspaceDecision::Stop)
            }
        }
    }

    fn hit_at(&self, row: usize, col: u16) -> Option<HitTarget> {
        if let Some((_, name)) = self.folder_rows.iter().find(|(r, _)| *r == row) {
            if let Some(idx) = self.folders.iter().position(|f| f == name) {
                return Some(HitTarget::Folder(idx));
            }
        }
        let column = usize::from(col).checked_sub(3)?;
        self.answers
            .get(row)?
            .iter()
            .find_map(|(range, idx)| range.contains(&column).then_some(HitTarget::Button(*idx)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HitTarget {
    Button(usize),
    Folder(usize),
}

fn path_sep(raw: &str) -> char {
    let windows = abyssalengine::platform::OS == abyssalengine::platform::Os::Windows;
    if raw.contains('\\') || (windows && !raw.contains('/')) {
        '\\'
    } else {
        '/'
    }
}

fn initial_seed(detected: Option<&str>, from: &str) -> String {
    if let Some(det) = detected.filter(|s| !s.trim().is_empty()) {
        let p = Path::new(det);
        if p.is_dir() {
            let sep = path_sep(det);
            return if det.ends_with(['/', '\\']) {
                det.to_string()
            } else {
                format!("{det}{sep}")
            };
        }
    }
    let sep = path_sep(from);
    let mut probe = Path::new(from);
    loop {
        if probe.is_dir() {
            let s = probe.to_string_lossy();
            return if s.ends_with(['/', '\\']) {
                s.into_owned()
            } else {
                format!("{s}{sep}")
            };
        }
        match probe.parent() {
            Some(parent) if parent != probe => probe = parent,
            _ => break,
        }
    }
    if let Some(home) = abyssalengine::platform::home_dir() {
        let s = home.to_string_lossy();
        return if s.ends_with(['/', '\\']) {
            s.into_owned()
        } else {
            format!("{s}{sep}")
        };
    }
    format!("{sep}")
}

fn expand_path(raw: &str) -> PathBuf {
    let windows = abyssalengine::platform::OS == abyssalengine::platform::Os::Windows;
    let trimmed = raw.trim();
    if trimmed == "~" {
        return abyssalengine::platform::home_dir().unwrap_or_else(|| PathBuf::from(trimmed));
    }
    let rest = trimmed
        .strip_prefix("~/")
        .or_else(|| windows.then(|| trimmed.strip_prefix("~\\")).flatten());
    if let Some(rest) = rest {
        if let Some(home) = abyssalengine::platform::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(trimmed)
}

fn expand_display_dir(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return abyssalengine::platform::home_dir().unwrap_or_else(|| PathBuf::from("."));
    }
    expand_path(trimmed)
}

fn split_folder_query(raw: &str, _expanded: &Path, sep: char) -> (PathBuf, String, String) {
    let windows = abyssalengine::platform::OS == abyssalengine::platform::Os::Windows;
    if raw == "~" {
        let dir = abyssalengine::platform::home_dir().unwrap_or_else(|| PathBuf::from("."));
        return (dir, format!("~{sep}"), String::new());
    }
    if raw.ends_with(['/', '\\']) {
        return (expand_display_dir(raw), raw.to_string(), String::new());
    }
    if let Some(idx) = raw.rfind(['/', '\\']) {
        let sep_len = raw[idx..].chars().next().map_or(1, char::len_utf8);
        let dir_slice = &raw[..idx + sep_len];
        let query = &raw[idx + sep_len..];
        let dir = if dir_slice == "~/" || (windows && dir_slice == "~\\") {
            abyssalengine::platform::home_dir().unwrap_or_else(|| PathBuf::from("."))
        } else {
            expand_display_dir(dir_slice)
        };
        return (dir, dir_slice.to_string(), query.to_string());
    }
    let fallback = abyssalengine::platform::home_dir().unwrap_or_else(|| PathBuf::from("."));
    (fallback, String::new(), raw.to_string())
}

fn button(label: &str, chosen: bool, refusal: bool) -> String {
    if chosen {
        let ink = if refusal { REMOVED } else { ACCENT };
        format!("{REVERSE}{ink} {label} {RESET}")
    } else {
        format!("{MUTED} {label} {RESET}")
    }
}

fn button_rows(state: &mut State, width: usize) -> Vec<String> {
    let buttons = state.buttons();
    let mut rows = vec![String::new()];
    state.answers = vec![Vec::new()];
    let mut column = 0usize;
    let choice = state.choice.min(buttons.len().saturating_sub(1));
    for (index, (label, _, refusal)) in buttons.iter().enumerate() {
        let label = ansi::truncate(label, width.saturating_sub(2));
        let button_w = ansi::width(&label) + 2;
        if column > 0 && column + 2 + button_w > width {
            rows.push(String::new());
            state.answers.push(Vec::new());
            column = 0;
        }
        if column > 0 {
            rows.last_mut().unwrap().push_str("  ");
            column += 2;
        }
        rows.last_mut()
            .unwrap()
            .push_str(&button(&label, index == choice, *refusal));
        state
            .answers
            .last_mut()
            .unwrap()
            .push((column..column + button_w, index));
        column += button_w;
    }
    rows
}

fn send(app: &mut App, decision: WorkspaceDecision, driver: &mut Driver) {
    let Some(session) = app.session else {
        return;
    };
    let Some(state) = app.workspace_wizard.as_mut() else {
        return;
    };
    let req = state.req.clone();
    state.sending = Some(driver.ask(|id| Command::WorkspaceReply {
        id,
        session,
        req,
        decision,
    }));
}

pub fn key(app: &mut App, key: &Key, driver: &mut Driver) {
    let Some(state) = app.workspace_wizard.as_mut() else {
        return;
    };
    if state.sending.is_some() {
        return;
    }
    if let Key::Mouse(mouse) = key {
        match mouse.kind {
            Click::Release => {
                if let Hit::Workspace(row) = draw::hit_at(app, mouse.row) {
                    click(app, row, mouse.col, driver);
                }
            }
            Click::WheelUp | Click::WheelDown => {
                let mult = app.effective_wheel_multiplier(mouse.modifiers);
                if let Some(state) = app.workspace_wizard.as_mut() {
                    state.wheel(mouse.kind == Click::WheelUp, mult);
                }
            }
            _ => {}
        }
        return;
    }
    if matches!(key, Key::Ctrl('c')) {
        send(app, WorkspaceDecision::Stop, driver);
        return;
    }
    let decision = match state.mode {
        Mode::Buttons => match key {
            Key::Left | Key::ShiftTab => {
                let len = state.buttons().len();
                state.choice = if *key == Key::ShiftTab && len > 0 {
                    (state.choice + len - 1) % len
                } else {
                    state.choice.saturating_sub(1)
                };
                None
            }
            Key::Right => {
                let len = state.buttons().len();
                state.choice = (state.choice + 1).min(len.saturating_sub(1));
                None
            }
            Key::Tab => {
                let len = state.buttons().len();
                if len > 0 {
                    state.choice = (state.choice + 1) % len;
                }
                None
            }
            Key::Up => {
                state.scroll_by(true, 1);
                None
            }
            Key::Down => {
                state.scroll_by(false, 1);
                None
            }
            Key::PageUp => {
                let step = state.visible.max(1);
                state.scroll_by(true, step);
                None
            }
            Key::PageDown => {
                let step = state.visible.max(1);
                state.scroll_by(false, step);
                None
            }
            Key::Enter => state.activate_button(state.choice),
            Key::Esc => Some(WorkspaceDecision::Stop),
            _ => None,
        },
        Mode::PathInput => match key {
            Key::Esc => {
                state.mode = Mode::Buttons;
                state.error = None;
                None
            }
            Key::Up => {
                state.folder_idx = state.folder_idx.saturating_sub(1);
                state.keep_folder_visible(MAX_DIR_ROWS);
                None
            }
            Key::Down => {
                if !state.folders.is_empty() {
                    state.folder_idx = (state.folder_idx + 1).min(state.folders.len() - 1);
                    state.keep_folder_visible(MAX_DIR_ROWS);
                }
                None
            }
            Key::Tab => {
                if !state.folders.is_empty() {
                    state.complete_folder(state.folder_idx);
                }
                None
            }
            Key::Enter => state.submit_path(),
            other => {
                let before = state.path.clone();
                let mut opts = editing::Options::single(MAX_PATH_CHARS, usize::MAX);
                opts.width = state.input_width.max(1);
                if state
                    .editing
                    .key(&mut state.path, &mut state.cursor, other, opts)
                    && state.path != before
                {
                    state.error = None;
                    state.folder_idx = 0;
                    state.folder_scroll = 0;
                    state.refresh_folders();
                }
                None
            }
        },
    };
    if let Some(decision) = decision {
        send(app, decision, driver);
    }
}

pub fn click(app: &mut App, row: usize, col: u16, driver: &mut Driver) {
    let target = app
        .workspace_wizard
        .as_ref()
        .filter(|s| s.sending.is_none())
        .and_then(|s| s.hit_at(row, col));
    let Some(target) = target else {
        return;
    };
    let decision = match target {
        HitTarget::Folder(idx) => {
            if let Some(state) = app.workspace_wizard.as_mut() {
                state.complete_folder(idx);
            }
            None
        }
        HitTarget::Button(idx) => app
            .workspace_wizard
            .as_mut()
            .and_then(|state| state.activate_button(idx)),
    };
    if let Some(decision) = decision {
        send(app, decision, driver);
    }
}

pub fn render(state: &mut State, cols: usize, rows: usize) -> (Sink, Option<(usize, usize)>) {
    let inner = cols.saturating_sub(4).max(1);
    let compact = rows <= 10;
    state.folder_rows.clear();
    state.answers.clear();

    if state.mode == Mode::PathInput {
        return render_path_input(state, cols, rows, inner, compact);
    }

    let title = match state.issue {
        WorkspaceIssue::Moved => format!("{WARN}{BOLD}Workspace moved{RESET}"),
        WorkspaceIssue::Missing => format!("{REMOVED}{BOLD}Workspace missing{RESET}"),
    };
    let mut body = Vec::new();
    match state.issue {
        WorkspaceIssue::Moved => {
            for line in ansi::wrap(&format!("From: {}", ansi::tame(&state.from)), inner) {
                body.push(format!("{MUTED}{line}{RESET}"));
            }
            if let Some(ref to) = state.detected {
                for line in ansi::wrap(&format!("To:   {}", ansi::tame(to)), inner) {
                    body.push(format!("{ACCENT}{line}{RESET}"));
                }
            }
            body.push(String::new());
            for line in ansi::wrap(
                "The next API call is paused. Nothing has been switched yet.",
                inner,
            ) {
                body.push(format!("{TEXT}{line}{RESET}"));
            }
        }
        WorkspaceIssue::Missing => {
            for line in ansi::wrap(&format!("Path: {}", ansi::tame(&state.from)), inner) {
                body.push(format!("{REMOVED}{line}{RESET}"));
            }
            body.push(String::new());
            for line in ansi::wrap(
                "This workspace folder no longer exists. Choose a folder to continue, or stay paused here.",
                inner,
            ) {
                body.push(format!("{TEXT}{line}{RESET}"));
            }
        }
    }
    if let Some(ref err) = state.error {
        body.push(String::new());
        for line in ansi::wrap(&ansi::tame(err), inner) {
            body.push(format!("{REMOVED}{line}{RESET}"));
        }
    }
    if state.sending.is_some() {
        body.push(format!("{MUTED}Checking folder…{RESET}"));
    }

    let buttons = button_rows(state, inner);
    let chrome = 2 + buttons.len() + 2 * usize::from(!compact);
    let cap = super::viewport::card_rows(
        (rows / 2).max(chrome + 3),
        chrome + 3,
        rows.saturating_sub(2),
    );
    let room = cap.saturating_sub(chrome).max(1);
    let total = body.len();
    state.max_scroll = if total <= room {
        0
    } else {
        total.saturating_sub(room.saturating_sub(1).max(1))
    };
    state.scroll = state.scroll.min(state.max_scroll);
    let above = state.scroll;

    let mut out = Sink::default();
    let title_room = cols.saturating_sub(5);
    out.chrome(
        draw::box_top(&ansi::truncate(&title, title_room), cols),
        Hit::None,
    );

    let (take, below) = if room >= 3 {
        let capacity = room - usize::from(above > 0);
        let below = above + capacity < total;
        let take = capacity - usize::from(below);
        (take.min(total.saturating_sub(above)), below)
    } else {
        (room.max(1), false)
    };
    state.visible = take;
    let left = total.saturating_sub(above + take);
    if above > 0 && room >= 3 {
        out.chrome(
            draw::boxed(
                &format!("{MUTED}↑ {above} rows above · wheel here{RESET}"),
                inner,
            ),
            Hit::None,
        );
    }
    for line in body.iter().skip(above).take(take) {
        out.boxed("", line, inner, Hit::None);
    }
    if below {
        out.chrome(
            draw::boxed(
                &format!("{MUTED}↓ {left} rows below · wheel here{RESET}"),
                inner,
            ),
            Hit::None,
        );
    }
    if !compact {
        out.chrome(draw::box_divider(cols), Hit::None);
    }
    for (row, line) in buttons.into_iter().enumerate() {
        out.chrome(draw::boxed(&line, inner), Hit::Workspace(row));
    }
    if !compact {
        out.chrome(
            draw::boxed(
                &format!(
                    "{FAINT}click an option · ← → choose · enter confirm · esc stay paused{RESET}"
                ),
                inner,
            ),
            Hit::None,
        );
    }
    out.chrome(draw::box_bottom(cols), Hit::None);
    (out, None)
}

fn render_path_input(
    state: &mut State,
    cols: usize,
    rows: usize,
    inner: usize,
    compact: bool,
) -> (Sink, Option<(usize, usize)>) {
    let prompt_prefix = format!("{ACCENT}>{RESET} ");
    let prompt_w = 2;
    let input_w = inner.saturating_sub(prompt_w).max(1);
    state.input_width = input_w;

    let (input_row, cursor_col) = super::editor::Projection::single_line(&state.path).window(
        state.cursor,
        input_w,
        3 + prompt_w,
    );

    let err_lines: Vec<String> = state
        .error
        .as_deref()
        .map(|err| ansi::wrap(&ansi::tame(err), inner))
        .unwrap_or_default();

    let fixed_chrome = 2 + 1 + err_lines.len() + 2 * usize::from(!compact);
    let max_card = rows.saturating_sub(2).max(fixed_chrome + 1);
    let folder_room = max_card
        .saturating_sub(fixed_chrome)
        .min(MAX_DIR_ROWS)
        .max(usize::from(!compact));
    state.keep_folder_visible(folder_room);

    let mut out = Sink::default();
    let title =
        format!("{ACCENT}{BOLD}Workspace folder{RESET} {MUTED}[ {TEXT}folder path{MUTED} ]{RESET}");
    let title_room = cols.saturating_sub(5);
    out.chrome(
        draw::box_top(&ansi::truncate(&title, title_room), cols),
        Hit::None,
    );

    if state.folders.is_empty() {
        if folder_room > 0 {
            out.chrome(
                draw::boxed(&format!("{FAINT}No matching subfolders{RESET}"), inner),
                Hit::None,
            );
        }
    } else {
        let end = (state.folder_scroll + folder_room).min(state.folders.len());
        let sep = path_sep(&state.path);
        for idx in state.folder_scroll..end {
            let name = &state.folders[idx];
            let selected = idx == state.folder_idx;
            let caret = if selected { "›" } else { " " };
            let ink = if selected { ACCENT } else { TEXT };
            let label = ansi::truncate(
                &format!("{}{}", ansi::tame(name), sep),
                inner.saturating_sub(2),
            );
            let line = if selected {
                format!("{ACCENT}{caret}{RESET} {ink}{BOLD}{label}{RESET}")
            } else {
                format!("{MUTED}{caret}{RESET} {ink}{label}{RESET}")
            };
            let hit_row = out.lines.len();
            out.chrome(draw::boxed(&line, inner), Hit::Workspace(hit_row));
            state.folder_rows.push((hit_row, name.clone()));
        }
    }

    if !compact {
        out.chrome(draw::box_divider(cols), Hit::None);
    }

    let row_idx = out.lines.len();
    let line = format!(
        "{prompt_prefix}{TEXT}{}{RESET}",
        ansi::tame(&input_row.text)
    );
    out.chrome(draw::boxed(&line, inner), Hit::None);
    let cursor_pos = Some((row_idx, cursor_col));

    for line in err_lines {
        out.chrome(
            draw::boxed(&format!("{REMOVED}{line}{RESET}"), inner),
            Hit::None,
        );
    }
    if state.sending.is_some() {
        out.chrome(
            draw::boxed(&format!("{MUTED}Checking folder…{RESET}"), inner),
            Hit::None,
        );
    }
    if !compact {
        out.chrome(
            draw::boxed(
                &format!("{FAINT}↑↓ folder · tab complete · enter switch · esc back{RESET}"),
                inner,
            ),
            Hit::None,
        );
    }
    out.chrome(draw::box_bottom(cols), Hit::None);
    (out, cursor_pos)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moved_wizard_uses_permission_style_box_without_auto_switching() {
        let mut state = State::new(
            "w1".into(),
            WorkspaceIssue::Moved,
            "/tmp/old-proj".into(),
            Some("/tmp/new-proj".into()),
        );
        let (sink, cursor) = render(&mut state, 80, 24);
        assert!(cursor.is_none());
        let plain = sink
            .lines
            .iter()
            .map(|l| ansi::plain(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(plain.contains("Workspace moved"), "{plain}");
        assert!(plain.contains("/tmp/old-proj"), "{plain}");
        assert!(plain.contains("/tmp/new-proj"), "{plain}");
        assert!(plain.contains("Nothing has been switched yet."), "{plain}");
        assert!(plain.contains("Switch workspace"), "{plain}");
        assert!(plain.contains("Other path"), "{plain}");
        assert!(plain.contains("Stay paused"), "{plain}");
        assert!(!plain.contains("1. Workspace"), "{plain}");
        assert!(!plain.contains("Allow once"), "{plain}");
        assert!(!plain.contains("Shell · full access once"), "{plain}");
        for line in &sink.lines {
            assert_eq!(ansi::width(line), 80);
        }
    }

    #[test]
    fn missing_wizard_path_input_lists_only_directories_without_bang_prefix() {
        let root = std::env::temp_dir().join(format!(
            "abyss-ws-wizard-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let alpha = root.join("alpha-dir");
        let beta = root.join("beta-dir");
        std::fs::create_dir_all(&alpha).unwrap();
        std::fs::create_dir_all(&beta).unwrap();
        std::fs::write(root.join("readme.txt"), "not a dir").unwrap();
        std::fs::write(root.join("binary.bin"), [0u8, 1u8, 2u8]).unwrap();

        let missing = root.join("deleted-project");
        let mut state = State::new(
            "w2".into(),
            WorkspaceIssue::Missing,
            missing.to_string_lossy().into_owned(),
            None,
        );
        state.open_path_input();
        let (sink, cursor) = render(&mut state, 80, 24);
        assert!(cursor.is_some());
        let plain = sink
            .lines
            .iter()
            .map(|l| ansi::plain(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(plain.contains("alpha-dir"), "{plain}");
        assert!(plain.contains("beta-dir"), "{plain}");
        assert!(!plain.contains("readme.txt"), "{plain}");
        assert!(!plain.contains("binary.bin"), "{plain}");
        assert!(!plain.contains("Shell · full access once"), "{plain}");
        assert!(!plain.contains("> !"), "{plain}");

        // Invalid path stays in path-input mode with inline error.
        state.path = missing.to_string_lossy().into_owned();
        state.cursor = state.path.len();
        assert!(state.submit_path().is_none());
        assert!(state
            .error
            .as_deref()
            .is_some_and(|e| e.contains("does not exist")));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tab_completes_selected_folder_and_enter_submits_existing_dir() {
        let root = std::env::temp_dir().join(format!(
            "abyss-ws-wizard-tab-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let target = root.join("moved-here");
        std::fs::create_dir_all(&target).unwrap();

        let mut state = State::new(
            "w3".into(),
            WorkspaceIssue::Missing,
            root.join("gone").to_string_lossy().into_owned(),
            None,
        );
        state.open_path_input();
        state.complete_folder(0);
        assert!(state.path.ends_with("moved-here/") || state.path.ends_with("moved-here\\"));
        let decision = state.submit_path();
        match decision {
            Some(WorkspaceDecision::Switch { path: Some(path) }) => {
                assert_eq!(Path::new(&path), target);
            }
            other => panic!("expected Switch to target, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
