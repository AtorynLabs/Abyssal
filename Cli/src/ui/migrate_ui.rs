//! Native Abyssal centered borderless migration wizard and realtime progress view.
//!
//! - Single persistent alternate-screen session from prompt -> progress -> receipt
//!   -> handoff into main Abyssal UI (`Option<term::Term>`). Never calls
//!   `stdin().read_line()` after `input::spawn()` owns stdin, preventing the
//!   blank-screen/deadlock race that previously forced pressing `Esc`.
//! - Flicker-free rendering: clears screen only on entry or resize, then uses
//!   DEC synchronized updates (`?2026h`/`?2026l`) and per-row `\x1b[2K` repaints.
//! - Clean full-width path flow above the checklist and an `install.sh`-style
//!   progress bar (`━`/`─`, bold `%`, elapsed time) below the last stage.
//! - `Esc` exits Abyssal cleanly without launching or copying anything.

use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use abyssalengine::store::identity::{
    self, LegacyBannerState, MigrationCheck, MigrationPhase, MigrationReport,
};
use abyssalengine::Error;

use super::ansi::{self, ACCENT, BOLD, CLEAR_LINE, MUTED, REMOVED, RESET, RULE, TEXT};
use super::cli_ui::{self, Badge};
use super::input::{self, Key};
use super::{banner, draw, term, theme};

/// Saved migration receipt `(formatted_text, block_width)` when the user presses
/// `Enter` to open Abyssal right after migrating, printed cleanly separated
/// above the themed session `Other` summary on exit.
static DEFERRED_RECEIPT: Mutex<Option<(String, usize)>> = Mutex::new(None);

/// Constant wall-clock braille spinner (100ms per frame, 1.0s full rotation).
/// Driven strictly by elapsed clock time rather than filesystem copy event bursts.
fn spinner_at(elapsed: Duration) -> char {
    const FRAMES: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    FRAMES[(elapsed.as_millis() / 100) as usize % FRAMES.len()]
}

/// Prints a saved migration receipt after leaving the main Abyssal TUI.
/// Returns `Some(block_width)` when something was printed so callers can draw
/// a matching hairline divider above the themed `Other` session block.
pub fn flush_deferred_receipt() -> Option<usize> {
    let saved = DEFERRED_RECEIPT
        .lock()
        .ok()
        .and_then(|mut slot| slot.take());
    if let Some((text, block_w)) = saved {
        print!("{text}");
        let _ = std::io::stdout().flush();
        return Some(block_w);
    }
    None
}

/// Outcome of the interactive migration wizard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrateOutcome {
    Migrated,
    Skipped,
    Dismissed,
    Paused,
    Discarded,
    Exit,
    Failed,
}

/// Flicker-free frame writer using synchronized updates and per-row repaints.
struct FrameWriter {
    initialized: bool,
    last_rows: usize,
    last_cols: usize,
}

impl FrameWriter {
    fn new() -> Self {
        Self {
            initialized: false,
            last_rows: 0,
            last_cols: 0,
        }
    }

    fn paint_centered(&mut self, lines: &[String], rows: usize, cols: usize) {
        let block_w = lines.iter().map(|l| ansi::width(l)).max().unwrap_or(0);
        let top_pad = rows.saturating_sub(lines.len()) / 2;
        let left_pad = " ".repeat(cols.saturating_sub(block_w) / 2);
        let resized = !self.initialized || rows != self.last_rows || cols != self.last_cols;

        let mut out = String::with_capacity(4096);
        out.push_str("\x1b[?2026h\x1b[?25l");
        if resized {
            out.push_str("\x1b[H\x1b[2J");
            self.initialized = true;
            self.last_rows = rows;
            self.last_cols = cols;
        }
        for r in 1..=rows {
            out.push_str(&format!("\x1b[{r};1H\x1b[2K"));
            if r > top_pad {
                let idx = r - top_pad - 1;
                if let Some(line) = lines.get(idx) {
                    if !line.is_empty() {
                        out.push_str(&left_pad);
                        out.push_str(line);
                    }
                }
            }
        }
        out.push_str("\x1b[?2026l");
        let _ = std::io::stdout().write_all(out.as_bytes());
        let _ = std::io::stdout().flush();
    }
}

fn load_banner_state(info: &MigrationCheck, project: Option<&Path>) -> (LegacyBannerState, String) {
    let state = identity::peek_legacy_banner_state(&info.source);
    if let Some(t) = state.theme.as_deref().and_then(theme::ThemeMode::parse) {
        if !info.destination.join("abyssal.toml").is_file() {
            theme::set_theme(t);
        }
    }
    let cwd_raw = project
        .map(|p| p.to_path_buf())
        .or_else(|| std::env::current_dir().ok())
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| ".".into());
    let cwd = draw::home(&cwd_raw);
    (state, cwd)
}

fn display_home_path(path: &Path, is_legacy_source: bool) -> String {
    let raw = path.display().to_string();
    if abyssalengine::platform::OS == abyssalengine::platform::Os::Windows {
        if is_legacy_source && raw.to_ascii_lowercase().ends_with("\\.rune") {
            return "%USERPROFILE%\\.rune".into();
        }
        if !is_legacy_source && raw.to_ascii_lowercase().ends_with("\\atoryn\\abyssal") {
            return "%LOCALAPPDATA%\\Atoryn\\Abyssal".into();
        }
        return raw;
    }
    draw::home(&raw)
}

fn summary_sentence(info: &MigrationCheck) -> String {
    if let Some(st) = &info.incomplete_migration {
        if st.source_matches {
            return format!(
                "Found paused migration ({}/{} files saved, {} sessions).",
                st.completed_files, st.total_files, st.sessions
            );
        }
        return format!(
            "Found paused migration from a different source ({}/{} files saved).",
            st.completed_files, st.total_files
        );
    }
    let mut parts: Vec<String> = Vec::new();
    if info.session_count == 1 {
        parts.push("1 session".into());
    } else {
        parts.push(format!("{} sessions", info.session_count));
    }
    if info.has_config {
        parts.push("config".into());
    }
    if info.has_vault {
        parts.push("encrypted API keys".into());
    }
    if info.has_browser_profiles {
        parts.push("browser profiles".into());
    }
    let joined = match parts.len() {
        0 => "data".into(),
        1 => parts[0].clone(),
        2 => format!("{} and {}", parts[0], parts[1]),
        _ => {
            let last = parts.pop().unwrap_or_default();
            format!("{}, and {last}", parts.join(", "))
        }
    };
    if info.destination_empty_skeleton {
        format!("Found {joined} (empty Abyssal folder ready).")
    } else {
        format!("Found {joined} ready to copy.")
    }
}

fn render_hero_lines(banner_state: &LegacyBannerState, cwd: &str, max_w: usize) -> Vec<String> {
    let mode_raw = banner_state.mode.as_deref().unwrap_or("ask");
    let (mode_name, mode_ink) = draw::mode_of(mode_raw);
    let model = banner_state.model.as_deref().unwrap_or("Select Models");
    let version = abyssalengine::DISPLAY_VERSION;
    let logo = banner::logo(theme::current_theme());
    let think_str =
        match super::thinking_label(banner_state.thinking, banner_state.effort.as_deref()) {
            Some(lbl) => format!(" {MUTED}{lbl}{RESET}"),
            None => String::new(),
        };

    let mut out = Vec::with_capacity(logo.len());
    for (row, pixels) in logo.into_iter().enumerate() {
        let mut line = pixels;
        if max_w >= 48 {
            match row {
                2 => line.push_str(&format!(
                    "    {ACCENT}{BOLD}Abyssal CLI{RESET}  {MUTED}{version}{RESET}"
                )),
                3 => line.push_str(&format!(
                    "    {TEXT}{model}{RESET}{think_str} {MUTED}·{RESET} {mode_ink}{BOLD}{mode_name}{RESET}"
                )),
                4 => line.push_str(&format!("    {MUTED}{cwd}{RESET}")),
                5 => line.push_str(&format!(
                    "    {MUTED}Quick: / commands · Tab complete · Esc cancel/stop · ? help{RESET}"
                )),
                _ => {}
            }
        }
        out.push(ansi::truncate(&line, max_w));
    }
    out
}

fn render_path_flow(src_disp: &str, dst_disp: &str, target_w: usize) -> String {
    let sep_overhead = 2 + 2 + 2; // "  " + " ❯  " (single space before ❯, two after)
    let fixed = ansi::width(src_disp) + ansi::width(dst_disp) + sep_overhead;
    let dashes = target_w.saturating_sub(fixed).max(6);
    format!(
        "{MUTED}{src_disp}{RESET}  {RULE}{}{RESET} {ACCENT}{BOLD}❯{RESET}  {ACCENT}{BOLD}{dst_disp}{RESET}",
        "─".repeat(dashes)
    )
}

/// Bottom progress bar styled after `install.sh`: solid accent fill (`━`),
/// dim rule track (`─`), and bold percentage (per-stage timings live on each
/// checklist row), matching the invisible hero width (`target_w`) above it.
fn render_bottom_progress_bar(target_w: usize, ratio: f32) -> String {
    let pct = (ratio * 100.0).round().clamp(0.0, 100.0) as usize;
    let tail_plain = format!(" {pct:>3}%");
    let (track_w, tail) = if target_w >= ansi::width(&tail_plain) + 8 {
        (
            target_w - ansi::width(&tail_plain),
            format!(" {TEXT}{BOLD}{pct:>3}%{RESET}"),
        )
    } else {
        (target_w.max(8), String::new())
    };
    let filled = ((ratio.clamp(0.0, 1.0) * track_w as f32).round() as usize).min(track_w);
    let empty = track_w.saturating_sub(filled);
    format!(
        "{ACCENT}{}{RESET}{RULE}{}{RESET}{tail}",
        "━".repeat(filled),
        "─".repeat(empty)
    )
}

fn render_prompt_screen(
    info: &MigrationCheck,
    banner_state: &LegacyBannerState,
    cwd: &str,
    options: &[(&str, &str, MigrateOutcome)],
    selected: usize,
    cols: usize,
) -> Vec<String> {
    let max_w = cols.saturating_sub(4).max(36);
    let label_w = options
        .iter()
        .map(|(l, _, _)| ansi::width(l))
        .max()
        .unwrap_or(12);

    let hero = render_hero_lines(banner_state, cwd, max_w);
    let hero_w = hero.iter().map(|l| ansi::width(l)).max().unwrap_or(54);
    let content_w = hero_w.clamp(48, max_w);
    let desc_max = content_w.saturating_sub(label_w + 8).max(16);
    let mut out = Vec::with_capacity(22);
    out.extend(hero);
    out.push(String::new());

    let src_disp = display_home_path(&info.source, true);
    let dst_disp = display_home_path(&info.destination, false);
    out.push(render_path_flow(&src_disp, &dst_disp, content_w));
    out.push(String::new());

    for line in ansi::wrap(&summary_sentence(info), content_w) {
        out.push(format!("{MUTED}{}{RESET}", line.trim_end()));
    }
    out.push(String::new());

    for (idx, (label, desc, _)) in options.iter().enumerate() {
        let is_sel = idx == selected;
        let pad = " ".repeat(label_w.saturating_sub(ansi::width(label)));
        let short_desc = ansi::truncate(desc, desc_max);
        if is_sel {
            out.push(format!(
                "{ACCENT}{BOLD}› {label}{pad}{RESET}      {ACCENT}{short_desc}{RESET}"
            ));
        } else {
            out.push(format!(
                "  {TEXT}{label}{pad}{RESET}   {MUTED}{short_desc}{RESET}"
            ));
        }
    }

    out.push(String::new());
    let keys = if options.len() == 3 {
        format!(
            "   {ACCENT}↑/↓{RESET} {MUTED}move{RESET}  {MUTED}·{RESET}  {ACCENT}1-3{RESET} {MUTED}select{RESET}  {MUTED}·{RESET}  {ACCENT}enter{RESET} {MUTED}confirm{RESET}  {MUTED}·{RESET}  {ACCENT}esc{RESET} {MUTED}exit{RESET}"
        )
    } else {
        format!(
            "   {ACCENT}↑/↓{RESET} {MUTED}move{RESET}  {MUTED}·{RESET}  {ACCENT}1-2{RESET} {MUTED}select{RESET}  {MUTED}·{RESET}  {ACCENT}enter{RESET} {MUTED}confirm{RESET}  {MUTED}·{RESET}  {ACCENT}esc{RESET} {MUTED}exit{RESET}"
        )
    };
    out.push(keys);
    out
}

fn drain_and_release(rx: &mpsc::Receiver<Key>) {
    while rx.try_recv().is_ok() {}
    input::release(rx);
}

fn drain_stale_keys(rx: &mpsc::Receiver<Key>, settle: Duration) -> bool {
    // Drain stale keys typed during the copy phase, including a lone ESC still
    // sitting in the input reader's disambiguation timeout (`ui.escape_timeout`)
    // or a bare CR held for `CR_DWELL_MS`. Returning false means stdin closed.
    let until = Instant::now() + settle;
    loop {
        while let Ok(key) = rx.try_recv() {
            let _ = key;
        }
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return true;
        }
        match rx.recv_timeout(remaining) {
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => return true,
            Err(mpsc::RecvTimeoutError::Disconnected) => return false,
        }
    }
}

fn wait_for_key_on_screen(
    rx: &mpsc::Receiver<Key>,
    term_guard: &term::Term,
    writer: &mut FrameWriter,
    lines: &[String],
) -> bool {
    // Returns true on Enter (continue into Abyssal), false on Esc/Ctrl+C/q.
    let settle_ms = super::runtime_configuration()
        .number("ui.escape_timeout")
        .saturating_add(60)
        .max(110);
    // Settle & drain stale copy-phase keys BEFORE revealing "enter open Abyssal"
    // so both fast automated input and real users never lose a fresh keypress.
    if !drain_stale_keys(rx, Duration::from_millis(settle_ms)) {
        return true;
    }
    let (mut rows, mut cols) = term_guard.size();
    writer.paint_centered(lines, rows as usize, cols as usize);
    loop {
        match rx.recv_timeout(Duration::from_millis(80)) {
            Ok(Key::Enter) => return true,
            Ok(Key::Esc | Key::Ctrl('c') | Key::Ctrl('d') | Key::Char('q')) => return false,
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let (r, c) = term_guard.size();
                if r != rows || c != cols {
                    rows = r;
                    cols = c;
                    writer.paint_centered(lines, rows as usize, cols as usize);
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return true,
        }
    }
}

fn locks_busy(info: &MigrationCheck) -> bool {
    info.source_locks.as_ref().is_some_and(|l| l.is_busy())
        || info.destination_locks.as_ref().is_some_and(|l| l.is_busy())
}

fn lock_summary(info: &MigrationCheck) -> (String, String) {
    let source = info
        .source_locks
        .as_ref()
        .filter(|l| l.is_busy())
        .map(|l| l.summary())
        .unwrap_or_else(|| "idle".into());
    let destination = info
        .destination_locks
        .as_ref()
        .filter(|l| l.is_busy())
        .map(|l| l.summary())
        .unwrap_or_else(|| "idle".into());
    (source, destination)
}

fn render_lock_prompt(
    info: &MigrationCheck,
    status: Option<&str>,
    selected: usize,
    cols: usize,
) -> Vec<String> {
    let max_w = cols.saturating_sub(4).max(36);
    let (source, destination) = lock_summary(info);
    let mut out = Vec::new();
    out.push(format!("{ACCENT}{BOLD}Active processes detected{RESET}"));
    out.push(String::new());
    for line in ansi::wrap(&format!("Rune source locks: {source}"), max_w.min(80)) {
        out.push(format!("{TEXT}{line}{RESET}"));
    }
    for line in ansi::wrap(
        &format!("Abyssal destination locks: {destination}"),
        max_w.min(80),
    ) {
        out.push(format!("{TEXT}{line}{RESET}"));
    }
    if let Some(status) = status {
        out.push(String::new());
        out.push(format!("{MUTED}{}{RESET}", ansi::truncate(status, max_w)));
    }
    out.push(String::new());
    let options = [
        (
            "Force-stop and retry",
            "Terminate active rune/abyss lock holders, re-check, then migrate",
        ),
        ("Exit", "Close without killing processes or copying files"),
    ];
    for (idx, (label, desc)) in options.iter().enumerate() {
        if idx == selected {
            out.push(format!(
                "{ACCENT}{BOLD}› {label}{RESET}      {ACCENT}{}{RESET}",
                ansi::truncate(desc, max_w.saturating_sub(label.len() + 8).max(20))
            ));
        } else {
            out.push(format!(
                "  {TEXT}{label}{RESET}   {MUTED}{}{RESET}",
                ansi::truncate(desc, max_w.saturating_sub(label.len() + 5).max(20))
            ));
        }
    }
    out.push(String::new());
    out.push(format!(
        "   {ACCENT}↑/↓{RESET} {MUTED}move{RESET}  {MUTED}·{RESET}  {ACCENT}1-2{RESET} {MUTED}select{RESET}  {MUTED}·{RESET}  {ACCENT}enter{RESET} {MUTED}confirm{RESET}  {MUTED}·{RESET}  {ACCENT}esc{RESET} {MUTED}exit{RESET}"
    ));
    out
}

/// Offer the standard Abyssal prompt when migration locks are held, kill the
/// holders on request, and re-check until clear (returns the refreshed check)
/// or the user exits (returns `None`).
pub fn resolve_active_locks(info: &MigrationCheck) -> Option<MigrationCheck> {
    if !locks_busy(info) {
        return Some(info.clone());
    }
    if !cli_ui::is_rich() {
        eprintln!(
            "Active Rune/Abyssal processes hold migration locks (source: {}, destination: {}).",
            lock_summary(info).0,
            lock_summary(info).1
        );
        eprint!("Force-stop them and retry migration? [y/N]: ");
        let _ = std::io::Write::flush(&mut std::io::stderr());
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            return None;
        }
        if !matches!(line.trim().to_ascii_lowercase().as_str(), "1" | "y" | "yes") {
            return None;
        }
        return match identity::force_stop_active_locks(info) {
            Ok(_) => {
                let updated = identity::check_migration(&info.source, &info.destination);
                if locks_busy(&updated) {
                    None
                } else {
                    Some(updated)
                }
            }
            Err(error) => {
                eprintln!("{error}");
                None
            }
        };
    }
    let Ok(term_guard) = term::Term::enter(false) else {
        return None;
    };
    let (tx, rx) = mpsc::channel();
    input::spawn(tx);
    let mut writer = FrameWriter::new();
    let (mut rows, mut cols) = term_guard.size();
    let mut current = info.clone();
    let mut status: Option<String> = None;
    let mut selected = 0usize;
    let mut lines = render_lock_prompt(&current, status.as_deref(), selected, cols as usize);
    writer.paint_centered(&lines, rows as usize, cols as usize);
    let mut kill_now = false;
    let mut exit_now = false;
    loop {
        match rx.recv_timeout(Duration::from_millis(80)) {
            Ok(Key::Up | Key::Char('k')) => {
                selected = selected.saturating_sub(1);
            }
            Ok(Key::Down | Key::Char('j')) => {
                selected = (selected + 1).min(1);
            }
            Ok(Key::Char('1')) | Ok(Key::Enter) if selected == 0 => {
                kill_now = true;
                break;
            }
            Ok(Key::Char('2')) | Ok(Key::Enter) if selected == 1 => {
                exit_now = true;
                break;
            }
            Ok(Key::Enter) => {
                kill_now = selected == 0;
                exit_now = selected == 1;
                break;
            }
            Ok(Key::Esc | Key::Ctrl('c') | Key::Ctrl('d') | Key::Char('q')) => {
                exit_now = true;
                break;
            }
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let (r, c) = term_guard.size();
                if r != rows || c != cols {
                    rows = r;
                    cols = c;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                exit_now = true;
                break;
            }
        }
        lines = render_lock_prompt(&current, status.as_deref(), selected, cols as usize);
        writer.paint_centered(&lines, rows as usize, cols as usize);
    }
    if exit_now {
        drain_and_release(&rx);
        drop(term_guard);
        return None;
    }
    if kill_now {
        let outcome = identity::force_stop_active_locks(&current);
        let refreshed = identity::check_migration(&current.source, &current.destination);
        if !locks_busy(&refreshed) {
            drain_and_release(&rx);
            drop(term_guard);
            return Some(refreshed);
        }
        status = Some(match outcome {
            Ok(pids) => format!(
                "Stopped {} process(es), but locks are still held. Retry or exit.",
                pids.len()
            ),
            Err(error) => format!("{error}"),
        });
        current = refreshed;
        selected = 0;
        lines = render_lock_prompt(&current, status.as_deref(), selected, cols as usize);
        writer.paint_centered(&lines, rows as usize, cols as usize);
        // Continue waiting for the user to choose retry or exit.
        loop {
            match rx.recv_timeout(Duration::from_millis(80)) {
                Ok(Key::Up | Key::Char('k')) => selected = 0,
                Ok(Key::Down | Key::Char('j')) => selected = 1,
                Ok(Key::Char('1')) => selected = 0,
                Ok(Key::Char('2')) => selected = 1,
                Ok(Key::Enter) => {
                    if selected == 0 {
                        if identity::force_stop_active_locks(&current).is_ok() {
                            let next =
                                identity::check_migration(&current.source, &current.destination);
                            if !locks_busy(&next) {
                                drain_and_release(&rx);
                                drop(term_guard);
                                return Some(next);
                            }
                            current = next;
                            status = Some("Locks are still held. Retry or exit.".into());
                        } else {
                            status = Some(
                                "Could not identify the active lock holders; close Rune/Abyssal manually."
                                    .into(),
                            );
                        }
                    } else {
                        drain_and_release(&rx);
                        drop(term_guard);
                        return None;
                    }
                }
                Ok(Key::Esc | Key::Ctrl('c') | Key::Ctrl('d') | Key::Char('q')) => {
                    drain_and_release(&rx);
                    drop(term_guard);
                    return None;
                }
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let (r, c) = term_guard.size();
                    if r != rows || c != cols {
                        rows = r;
                        cols = c;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    drain_and_release(&rx);
                    drop(term_guard);
                    return None;
                }
            }
            lines = render_lock_prompt(&current, status.as_deref(), selected, cols as usize);
            writer.paint_centered(&lines, rows as usize, cols as usize);
        }
    }
    drain_and_release(&rx);
    drop(term_guard);
    None
}

/// Interactive prompt -> live progress -> receipt -> optional seamless `Term`
/// handoff into `ui::run_with_term` so there is never a blank screen, never a
/// `stdin().read_line()` deadlock, and never a flicker between stages.
pub fn run_interactive(
    info: &MigrationCheck,
    project: Option<&Path>,
    allow_dismiss: bool,
    keep_term_for_ui: bool,
) -> (MigrateOutcome, Option<MigrationReport>, Option<term::Term>) {
    theme::init();
    let resolved = if locks_busy(info) {
        match resolve_active_locks(info) {
            Some(updated) => Some(updated),
            None => return (MigrateOutcome::Exit, None, None),
        }
    } else {
        None
    };
    let info = resolved.as_ref().unwrap_or(info);
    let (banner_state, cwd) = load_banner_state(info, project);
    if !cli_ui::is_rich() {
        return match prompt_choice_inline(info, allow_dismiss, false) {
            MigrateOutcome::Migrated => {
                match identity::migrate_legacy_home(&info.source, &info.destination, false) {
                    Ok(rep) => (MigrateOutcome::Migrated, Some(rep), None),
                    Err(err) => {
                        eprintln!("  {err}");
                        (MigrateOutcome::Failed, None, None)
                    }
                }
            }
            other => (other, None, None),
        };
    }

    let Ok(term_guard) = term::Term::enter(false) else {
        return match prompt_choice_inline(info, allow_dismiss, true) {
            MigrateOutcome::Migrated => {
                match identity::migrate_legacy_home(&info.source, &info.destination, false) {
                    Ok(rep) => (MigrateOutcome::Migrated, Some(rep), None),
                    Err(err) => {
                        eprintln!("{}", cli_ui::notice(Badge::Fail, &err.to_string(), true));
                        (MigrateOutcome::Failed, None, None)
                    }
                }
            }
            other => (other, None, None),
        };
    };

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ChoiceAction {
        StartResume,
        StartFreshReset,
        Skip,
        Dismiss,
        Discard,
        Exit,
    }

    let options: Vec<(&str, &str, ChoiceAction)> = if let Some(st) = &info.incomplete_migration {
        if st.source_matches {
            vec![
                (
                    "Resume migration",
                    "Continue from saved progress (Recommended)",
                    ChoiceAction::StartResume,
                ),
                (
                    "Restart from scratch",
                    "Delete temporary copy and start over",
                    ChoiceAction::StartFreshReset,
                ),
                (
                    "Discard & exit",
                    "Remove temporary copy without touching Rune",
                    ChoiceAction::Discard,
                ),
            ]
        } else {
            vec![
                (
                    "Restart from scratch",
                    "Delete old partial copy and start over",
                    ChoiceAction::StartFreshReset,
                ),
                (
                    "Discard & exit",
                    "Remove temporary copy without touching Rune",
                    ChoiceAction::Discard,
                ),
            ]
        }
    } else if allow_dismiss {
        vec![
            (
                "Migrate now",
                "Copy data safely into Abyssal (Recommended)",
                ChoiceAction::StartResume,
            ),
            (
                "Skip for now",
                "Open empty and ask again next launch",
                ChoiceAction::Skip,
            ),
            (
                "Start fresh",
                "Stay empty and stop asking at startup",
                ChoiceAction::Dismiss,
            ),
        ]
    } else {
        vec![
            (
                "Migrate now",
                "Copy Rune data safely into Abyssal",
                ChoiceAction::StartResume,
            ),
            (
                "Exit",
                "Close without copying any files",
                ChoiceAction::Exit,
            ),
        ]
    };

    let render_opts: Vec<(&str, &str, MigrateOutcome)> = options
        .iter()
        .map(|(l, d, a)| {
            let o = match a {
                ChoiceAction::StartResume | ChoiceAction::StartFreshReset => {
                    MigrateOutcome::Migrated
                }
                ChoiceAction::Skip => MigrateOutcome::Skipped,
                ChoiceAction::Dismiss => MigrateOutcome::Dismissed,
                ChoiceAction::Discard => MigrateOutcome::Discarded,
                ChoiceAction::Exit => MigrateOutcome::Exit,
            };
            (*l, *d, o)
        })
        .collect();

    let (tx, rx) = mpsc::channel();
    input::spawn(tx);
    let mut writer = FrameWriter::new();
    let mut selected = 0usize;
    let mut action = ChoiceAction::Exit;
    let (mut rows, mut cols) = term_guard.size();
    writer.paint_centered(
        &render_prompt_screen(
            info,
            &banner_state,
            &cwd,
            &render_opts,
            selected,
            cols as usize,
        ),
        rows as usize,
        cols as usize,
    );

    loop {
        let key = match rx.recv_timeout(Duration::from_millis(80)) {
            Ok(k) => k,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let (r, c) = term_guard.size();
                if r != rows || c != cols {
                    rows = r;
                    cols = c;
                    writer.paint_centered(
                        &render_prompt_screen(
                            info,
                            &banner_state,
                            &cwd,
                            &render_opts,
                            selected,
                            cols as usize,
                        ),
                        rows as usize,
                        cols as usize,
                    );
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };

        let mut redraw = false;
        match key {
            Key::Up | Key::Char('k') => {
                selected = selected.saturating_sub(1);
                redraw = true;
            }
            Key::Down | Key::Char('j') => {
                selected = (selected + 1).min(options.len().saturating_sub(1));
                redraw = true;
            }
            Key::Char('1') => {
                action = options[0].2;
                break;
            }
            Key::Char('2') => {
                if options.len() > 1 {
                    action = options[1].2;
                    break;
                }
            }
            Key::Char('3') => {
                if options.len() > 2 {
                    action = options[2].2;
                    break;
                }
            }
            Key::Enter => {
                action = options[selected].2;
                break;
            }
            Key::Esc | Key::Ctrl('c') | Key::Ctrl('d') | Key::Char('q') => {
                action = ChoiceAction::Exit;
                break;
            }
            _ => {}
        }

        if redraw {
            writer.paint_centered(
                &render_prompt_screen(
                    info,
                    &banner_state,
                    &cwd,
                    &render_opts,
                    selected,
                    cols as usize,
                ),
                rows as usize,
                cols as usize,
            );
        }
    }

    let resume = match action {
        ChoiceAction::StartResume => true,
        ChoiceAction::StartFreshReset => false,
        ChoiceAction::Discard => {
            let _ = identity::discard_staging(&info.destination);
            drain_and_release(&rx);
            drop(term_guard);
            println!(
                "{}",
                cli_ui::notice(
                    Badge::Info,
                    "Paused migration discarded. Original Rune data stayed untouched.",
                    true,
                )
            );
            return (MigrateOutcome::Discarded, None, None);
        }
        ChoiceAction::Skip | ChoiceAction::Dismiss => {
            let out = if action == ChoiceAction::Skip {
                MigrateOutcome::Skipped
            } else {
                MigrateOutcome::Dismissed
            };
            drain_and_release(&rx);
            if keep_term_for_ui {
                let opening = vec![format!("  {ACCENT}{BOLD}Opening Abyssal…{RESET}")];
                let (r, c) = term_guard.size();
                writer.paint_centered(&opening, r as usize, c as usize);
                return (out, None, Some(term_guard));
            }
            drop(term_guard);
            return (out, None, None);
        }
        ChoiceAction::Exit => {
            drain_and_release(&rx);
            drop(term_guard);
            return (MigrateOutcome::Exit, None, None);
        }
    };

    // Keep the exact same Term & rx alive right into frame 0 of progress!
    let (result, final_lines, elapsed, block_w, spam_exit) = drive_progress_loop(
        &info.source,
        &info.destination,
        &banner_state,
        &cwd,
        false,
        resume,
        Some(&term_guard),
        Some(&mut writer),
        Some(&rx),
    );

    if matches!(&result, Err(e) if e == PAUSED_MARKER) {
        let saved_info = identity::inspect_staging(&info.destination, Some(&info.source));
        if spam_exit {
            drain_and_release(&rx);
            drop(term_guard);
            print_paused_notice(saved_info.as_ref());
            return (MigrateOutcome::Paused, None, None);
        }
        let keep = prompt_pause_choice(
            &rx,
            &term_guard,
            &mut writer,
            &final_lines,
            saved_info.as_ref(),
        );
        drain_and_release(&rx);
        drop(term_guard);
        if keep {
            print_paused_notice(saved_info.as_ref());
            return (MigrateOutcome::Paused, None, None);
        }
        let _ = identity::discard_staging(&info.destination);
        println!(
            "{}",
            cli_ui::notice(
                Badge::Info,
                "Paused migration discarded. Original Rune data stayed untouched.",
                true,
            )
        );
        return (MigrateOutcome::Discarded, None, None);
    }

    if keep_term_for_ui {
        let mut screen_lines = final_lines.clone();
        screen_lines.push(String::new());
        match &result {
            Ok(rep) => {
                screen_lines.push(cli_ui::notice(
                    Badge::Ok,
                    &format!(
                        "{} session(s), {} file(s) copied in {elapsed:.1}s. Original Rune data untouched.",
                        rep.sessions_migrated, rep.files_copied
                    ),
                    true,
                ));
                screen_lines.push(String::new());
                screen_lines.push(format!(
                    "  {ACCENT}enter{RESET} {MUTED}open Abyssal{RESET}  {MUTED}·{RESET}  {ACCENT}esc{RESET} {MUTED}exit{RESET}"
                ));
            }
            Err(err) => {
                screen_lines.push(migration_failure_notice(err, block_w));
                screen_lines.push(String::new());
                screen_lines.push(format!(
                    "  {ACCENT}enter{RESET} {MUTED}open Abyssal{RESET}  {MUTED}·{RESET}  {ACCENT}esc{RESET} {MUTED}exit{RESET}"
                ));
            }
        }
        let go_open = wait_for_key_on_screen(&rx, &term_guard, &mut writer, &screen_lines);
        drain_and_release(&rx);
        if go_open {
            let receipt = format_scrollback_receipt(&final_lines, &result, elapsed);
            if let Ok(mut slot) = DEFERRED_RECEIPT.lock() {
                *slot = Some((receipt, block_w));
            }
            let opening = vec![format!("  {ACCENT}{BOLD}Opening Abyssal…{RESET}")];
            let (r, c) = term_guard.size();
            writer.paint_centered(&opening, r as usize, c as usize);
            let outcome = match &result {
                Ok(_) => MigrateOutcome::Migrated,
                Err(_) => MigrateOutcome::Failed,
            };
            return (outcome, result.ok(), Some(term_guard));
        }
        drop(term_guard);
        print_scrollback_receipt(&final_lines, &result, elapsed);
        return (MigrateOutcome::Exit, result.ok(), None);
    }

    drain_and_release(&rx);
    drop(term_guard);
    print_scrollback_receipt(&final_lines, &result, elapsed);
    match result {
        Ok(rep) => (MigrateOutcome::Migrated, Some(rep), None),
        Err(_) => (MigrateOutcome::Failed, None, None),
    }
}

const PAUSED_MARKER: &str = "__ABYSSAL_MIGRATION_PAUSED__";

fn print_paused_notice(saved: Option<&identity::StagingInfo>) {
    let summary = match saved {
        Some(st) => format!(
            "Migration paused · {}/{} files saved safely. Original Rune data untouched.",
            st.completed_files, st.total_files
        ),
        None => "Migration paused safely. Original Rune data untouched.".into(),
    };
    println!();
    println!("{}", cli_ui::notice(Badge::Warn, &summary, true));
    println!(
        "{}",
        cli_ui::hint(
            "Run `abyss` or `abyss -migrate` to resume (or `abyss -migrate --discard` to clean up).",
            true
        )
    );
}

fn prompt_pause_choice(
    rx: &mpsc::Receiver<Key>,
    term_guard: &term::Term,
    writer: &mut FrameWriter,
    progress_lines: &[String],
    saved: Option<&identity::StagingInfo>,
) -> bool {
    let mut selected = 0usize; // 0 = Resume later, 1 = Discard & exit
    let render = |sel: usize| -> Vec<String> {
        let mut lines = progress_lines.to_vec();
        lines.push(String::new());
        let msg = match saved {
            Some(st) => format!(
                "Paused safely ({}/{} files saved). Original Rune data untouched.",
                st.completed_files, st.total_files
            ),
            None => "Paused safely. Original Rune data untouched.".into(),
        };
        lines.push(cli_ui::notice(Badge::Warn, &msg, true));
        lines.push(String::new());
        let opts = [
            (
                "Resume later",
                "Keep progress and exit (resume next launch)",
            ),
            ("Discard & exit", "Delete temporary copy and exit cleanly"),
        ];
        for (i, (lbl, desc)) in opts.iter().enumerate() {
            let pad = " ".repeat(14usize.saturating_sub(ansi::width(lbl)));
            if i == sel {
                lines.push(format!(
                    "{ACCENT}{BOLD}› {lbl}{pad}{RESET}      {ACCENT}{desc}{RESET}"
                ));
            } else {
                lines.push(format!("  {TEXT}{lbl}{pad}{RESET}   {MUTED}{desc}{RESET}"));
            }
        }
        lines.push(String::new());
        lines.push(format!(
            "   {ACCENT}↑/↓{RESET} {MUTED}move{RESET}  {MUTED}·{RESET}  {ACCENT}1-2{RESET} {MUTED}select{RESET}  {MUTED}·{RESET}  {ACCENT}enter{RESET} {MUTED}confirm{RESET}  {MUTED}·{RESET}  {ACCENT}esc / ctrl+c{RESET} {MUTED}keep & exit{RESET}"
        ));
        lines
    };

    let (mut rows, mut cols) = term_guard.size();
    writer.paint_centered(&render(selected), rows as usize, cols as usize);
    while rx.try_recv().is_ok() {}
    loop {
        match rx.recv_timeout(Duration::from_millis(80)) {
            Ok(Key::Up | Key::Char('k')) => {
                selected = 0;
                writer.paint_centered(&render(selected), rows as usize, cols as usize);
            }
            Ok(Key::Down | Key::Char('j')) => {
                selected = 1;
                writer.paint_centered(&render(selected), rows as usize, cols as usize);
            }
            Ok(Key::Char('1')) => return true,
            Ok(Key::Char('2')) => return false,
            Ok(Key::Enter) => return selected == 0,
            Ok(Key::Esc | Key::Ctrl('c') | Key::Ctrl('d') | Key::Char('q')) => return true,
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let (r, c) = term_guard.size();
                if r != rows || c != cols {
                    rows = r;
                    cols = c;
                    writer.paint_centered(&render(selected), rows as usize, cols as usize);
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return true,
        }
    }
}

fn prompt_choice_inline(info: &MigrationCheck, allow_dismiss: bool, rich: bool) -> MigrateOutcome {
    let width = cli_ui::cols();
    print!(
        "{}",
        cli_ui::header(
            "Abyssal CLI",
            Some(&format!(
                "{} · legacy Rune data found",
                abyssalengine::DISPLAY_VERSION
            )),
            width,
            rich,
        )
    );
    println!(
        "{}",
        cli_ui::kv("Source", &display_home_path(&info.source, true), 14, rich)
    );
    println!(
        "{}",
        cli_ui::kv(
            "Destination",
            &display_home_path(&info.destination, false),
            14,
            rich
        )
    );
    println!("{}", cli_ui::hint(&summary_sentence(info), rich));
    println!();
    println!("  [1] Migrate now  (Recommended)");
    if allow_dismiss {
        println!("  [2] Skip for now  (ask again next launch)");
        println!("  [3] Start fresh  (stop asking at startup)");
        println!("  [q] Exit");
        eprint!("\n  Choice [1/2/3/q] (default q): ");
    } else {
        println!("  [2] Exit");
        eprint!("\n  Choice [1/2] (default 2): ");
    }
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return MigrateOutcome::Exit;
    }
    match line.trim().to_ascii_lowercase().as_str() {
        "1" | "y" | "yes" => MigrateOutcome::Migrated,
        "2" if allow_dismiss => MigrateOutcome::Skipped,
        "3" if allow_dismiss => MigrateOutcome::Dismissed,
        _ => MigrateOutcome::Exit,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StageState {
    Pending,
    Active,
    Done,
    Failed,
}

#[derive(Debug, Clone)]
struct Stage {
    label: &'static str,
    state: StageState,
    detail: String,
    started_at: Option<Instant>,
    ended_at: Option<Instant>,
}

impl Stage {
    fn new(
        label: &'static str,
        state: StageState,
        detail: String,
        started_at: Option<Instant>,
    ) -> Self {
        Self {
            label,
            state,
            detail,
            started_at,
            ended_at: None,
        }
    }

    fn start(&mut self, now: Instant) {
        if self.started_at.is_none() {
            self.started_at = Some(now);
        }
        self.ended_at = None;
        self.state = StageState::Active;
    }

    fn finish(&mut self, now: Instant) {
        if self.started_at.is_none() {
            self.started_at = Some(now);
        }
        if self.ended_at.is_none() {
            self.ended_at = Some(now);
        }
        self.state = StageState::Done;
    }

    fn elapsed_secs(&self, now: Instant) -> Option<f32> {
        let start = self.started_at?;
        let end = self.ended_at.unwrap_or(now);
        Some(end.saturating_duration_since(start).as_secs_f32())
    }
}

struct ProgressModel {
    stages: [Stage; 6],
    total_files: usize,
    done_files: usize,
    current_item: String,
    started: Instant,
    dry_run: bool,
    failed: Option<String>,
}

impl ProgressModel {
    fn new(dry_run: bool) -> Self {
        let now = Instant::now();
        Self {
            stages: [
                Stage::new(
                    "Scan legacy Rune data",
                    StageState::Active,
                    "inspecting…".into(),
                    Some(now),
                ),
                Stage::new(
                    "Copy sessions & files",
                    StageState::Pending,
                    String::new(),
                    None,
                ),
                Stage::new(
                    "Rename browser profiles",
                    StageState::Pending,
                    String::new(),
                    None,
                ),
                Stage::new(
                    "Migrate abyssal.toml",
                    StageState::Pending,
                    String::new(),
                    None,
                ),
                Stage::new(
                    "Backup & verify abyssal.db",
                    StageState::Pending,
                    String::new(),
                    None,
                ),
                Stage::new(
                    "Verify credentials & finalize",
                    StageState::Pending,
                    String::new(),
                    None,
                ),
            ],
            total_files: 0,
            done_files: 0,
            current_item: String::new(),
            started: now,
            dry_run,
            failed: None,
        }
    }

    fn apply(&mut self, phase: MigrationPhase) {
        self.apply_at(phase, Instant::now());
    }

    fn apply_at(&mut self, phase: MigrationPhase, now: Instant) {
        match phase {
            MigrationPhase::Scanning => {
                self.stages[0].start(now);
                self.stages[0].detail = "inspecting…".into();
            }
            MigrationPhase::Scanned {
                total_files,
                total_sessions,
            } => {
                self.total_files = total_files;
                self.stages[0].finish(now);
                self.stages[0].detail = format!("{total_sessions} sessions · {total_files} files");
                self.stages[1].start(now);
                self.stages[1].detail = format!("0/{total_files}");
            }
            MigrationPhase::Copying {
                done_files,
                total_files,
                current_item,
            } => {
                self.done_files = done_files;
                self.total_files = total_files.max(done_files);
                self.current_item = current_item;
                self.stages[0].finish(now);
                self.stages[1].start(now);
                self.stages[1].detail =
                    format!("{done_files}/{} · {}", self.total_files, self.current_item);
            }
            MigrationPhase::CopyDone { copied_files } => {
                self.done_files = copied_files;
                self.stages[0].finish(now);
                self.stages[1].finish(now);
                self.stages[1].detail = format!("{copied_files} files copied");
            }
            MigrationPhase::BrowserProfilesStarting { total_files } => {
                self.finish_up_to(1, now);
                self.stages[2].start(now);
                self.stages[2].detail = if total_files > 0 {
                    format!("0/{total_files}")
                } else {
                    "checking profiles…".into()
                };
            }
            MigrationPhase::BrowserProfilesCopying {
                done_files,
                total_files,
                current_profile,
            } => {
                self.finish_up_to(1, now);
                self.stages[2].start(now);
                self.stages[2].detail = format!("{done_files}/{total_files} · {current_profile}");
            }
            MigrationPhase::BrowserProfilesDone { renamed } => {
                self.finish_up_to(1, now);
                self.stages[2].finish(now);
                self.stages[2].detail = if renamed > 0 {
                    format!("{renamed} profiles renamed")
                } else {
                    "kept as-is".into()
                };
            }
            MigrationPhase::ConfigMigrating => {
                self.finish_up_to(2, now);
                self.stages[3].start(now);
                self.stages[3].detail = "validating TOML…".into();
            }
            MigrationPhase::ConfigDone => {
                self.finish_up_to(2, now);
                self.stages[3].finish(now);
                self.stages[3].detail = "updated & validated".into();
            }
            MigrationPhase::DbBackingUp { sessions } => {
                self.finish_up_to(3, now);
                self.stages[4].start(now);
                self.stages[4].detail = format!("backup ({sessions} sessions)…");
            }
            MigrationPhase::DbVerified { sessions } => {
                self.finish_up_to(3, now);
                self.stages[4].finish(now);
                self.stages[4].detail = format!("{sessions} sessions verified");
            }
            MigrationPhase::SecretsVerifying => {
                self.finish_up_to(4, now);
                self.stages[5].start(now);
                self.stages[5].detail = "checking credentials…".into();
            }
            MigrationPhase::SecretsVerified => {
                self.finish_up_to(4, now);
                self.stages[5].start(now);
                self.stages[5].detail = "credentials verified…".into();
            }
            MigrationPhase::Finalizing => {
                self.finish_up_to(4, now);
                self.stages[5].start(now);
                self.stages[5].detail = "finalizing marker…".into();
            }
            MigrationPhase::Done => {
                for (idx, s) in self.stages.iter_mut().enumerate() {
                    if s.state != StageState::Done {
                        s.finish(now);
                        if idx == 5 {
                            s.detail = if self.dry_run {
                                "previewed".into()
                            } else {
                                "verified & finalized".into()
                            };
                        } else if s.detail.is_empty() {
                            s.detail = if self.dry_run {
                                "previewed".into()
                            } else {
                                "done".into()
                            };
                        }
                    }
                }
            }
        }
    }

    fn finish_up_to(&mut self, idx: usize, now: Instant) {
        for i in 0..=idx {
            if self.stages[i].state != StageState::Done {
                self.stages[i].finish(now);
                if self.stages[i].detail.is_empty() {
                    self.stages[i].detail = "skipped".into();
                } else if i == 1 {
                    self.stages[i].detail = format!("{} files copied", self.done_files);
                }
            }
        }
    }

    fn mark_failed(&mut self, err: String) {
        let now = Instant::now();
        if let Some(s) = self
            .stages
            .iter_mut()
            .find(|s| s.state == StageState::Active)
        {
            s.state = StageState::Failed;
            s.ended_at = Some(now);
            s.detail = "failed".into();
        }
        self.failed = Some(err);
    }

    fn progress_ratio(&self) -> f32 {
        if matches!(self.stages[5].state, StageState::Done) {
            return 1.0;
        }
        if self.stages[5].state == StageState::Active {
            return 0.94;
        }
        if self.stages[4].state == StageState::Active {
            return 0.80;
        }
        if self.stages[3].state == StageState::Active {
            return 0.72;
        }
        if self.total_files > 0 && self.done_files > 0 {
            let f = (self.done_files as f32 / self.total_files as f32).clamp(0.0, 1.0);
            return 0.08 + f * 0.60;
        }
        if self.stages[0].state == StageState::Done {
            return 0.08;
        }
        0.02
    }

    fn render_stage_lines(&self, now: Instant, width: usize) -> Vec<String> {
        let spin = spinner_at(now.saturating_duration_since(self.started));
        let label_w = 29usize;
        let mut lines = Vec::with_capacity(self.stages.len());
        for stage in &self.stages {
            let mark = match stage.state {
                StageState::Done => Badge::Ok.styled(true),
                StageState::Failed => Badge::Fail.styled(true),
                StageState::Active => format!("{ACCENT}{spin}{RESET}"),
                StageState::Pending => Badge::Inactive.styled(true),
            };
            let label_pad = " ".repeat(label_w.saturating_sub(ansi::width(stage.label)));
            let label_ink = match stage.state {
                StageState::Pending => MUTED,
                StageState::Failed => REMOVED,
                _ => TEXT,
            };
            let timer_only = stage
                .elapsed_secs(now)
                .map(|s| format!("{s:.1}s"))
                .unwrap_or_default();
            let timer_sep = if stage.detail.is_empty() || timer_only.is_empty() {
                timer_only.clone()
            } else {
                format!(" · {timer_only}")
            };
            let timer_w = ansi::width(&timer_sep);
            let detail_max = width
                .saturating_sub(label_w + 4 + timer_w)
                .max(if stage.detail.is_empty() { 0 } else { 8 });
            let detail = ansi::truncate(&stage.detail, detail_max);
            if detail.is_empty() && timer_only.is_empty() {
                lines.push(format!("{mark} {label_ink}{}{RESET}", stage.label));
            } else if detail.is_empty() {
                lines.push(format!(
                    "{mark} {label_ink}{}{label_pad}{RESET}  {MUTED}{timer_only}{RESET}",
                    stage.label
                ));
            } else {
                lines.push(format!(
                    "{mark} {label_ink}{}{label_pad}{RESET}  {MUTED}{detail} · {timer_only}{RESET}",
                    stage.label
                ));
            }
        }
        lines
    }
}

/// Run migration directly with live centered progress (used by `abyss -migrate --yes`).
/// On `Err((message, already_printed))`, `already_printed == true` means the
/// themed error block has already been written to stderr.
pub fn run_with_progress(
    src: &Path,
    dst: &Path,
    project: Option<&Path>,
    dry_run: bool,
    resume: bool,
    force_json: bool,
) -> Result<MigrationReport, (String, bool)> {
    abyssalengine::platform::install_shutdown_signal();
    if force_json || !cli_ui::is_rich() {
        let cancel = Arc::new(AtomicBool::new(false));
        return identity::migrate_legacy_home_resumable(
            src,
            dst,
            dry_run,
            resume,
            &cancel,
            &mut |_| {},
        )
        .map_err(|e| {
            let msg = match e {
                Error::Cancelled => "migration paused safely; re-run to resume".into(),
                other => other.to_string(),
            };
            (msg, false)
        });
    }
    theme::init();
    let check = identity::check_migration(src, dst);
    let (banner_state, cwd) = load_banner_state(&check, project);
    let alt_screen = term::Term::enter(false).ok();
    let mut writer = FrameWriter::new();
    let (result, final_lines, elapsed, _, _) = drive_progress_loop(
        src,
        dst,
        &banner_state,
        &cwd,
        dry_run,
        resume,
        alt_screen.as_ref(),
        Some(&mut writer),
        None,
    );
    drop(alt_screen);
    if matches!(&result, Err(e) if e == PAUSED_MARKER) {
        let saved = identity::inspect_staging(dst, Some(src));
        print_paused_notice(saved.as_ref());
        return Err(("migration paused safely; re-run to resume".into(), true));
    }
    print_scrollback_receipt(&final_lines, &result, elapsed);
    result.map_err(|err| (err, true))
}

#[allow(clippy::too_many_arguments)]
fn drive_progress_loop(
    src: &Path,
    dst: &Path,
    banner_state: &LegacyBannerState,
    cwd: &str,
    dry_run: bool,
    resume: bool,
    alt_screen: Option<&term::Term>,
    mut existing_writer: Option<&mut FrameWriter>,
    key_rx: Option<&mpsc::Receiver<Key>>,
) -> (
    Result<MigrationReport, String>,
    Vec<String>,
    f32,
    usize,
    bool,
) {
    abyssalengine::platform::install_shutdown_signal();
    let src_disp = display_home_path(src, true);
    let dst_disp = display_home_path(dst, false);
    let mut local_writer = FrameWriter::new();
    let (mut rows, mut cols) = alt_screen
        .map(|t| (t.size().0 as usize, t.size().1 as usize))
        .unwrap_or_else(|| (cli_ui::rows(), cli_ui::cols()));

    let mut model = ProgressModel::new(dry_run);
    let render_full = |model: &ProgressModel,
                       now: Instant,
                       cols: usize,
                       pausing: bool,
                       show_hint: bool|
     -> (Vec<String>, usize) {
        let max_w = cols.saturating_sub(4).max(40);
        let hero = render_hero_lines(banner_state, cwd, max_w);
        let hero_w = hero.iter().map(|l| ansi::width(l)).max().unwrap_or(58);
        let block_w = hero_w.clamp(48, max_w);
        let mut lines = Vec::with_capacity(22);
        lines.extend(hero);
        lines.push(String::new());
        lines.push(render_path_flow(&src_disp, &dst_disp, block_w));
        lines.push(String::new());
        lines.extend(model.render_stage_lines(now, block_w));
        lines.push(String::new());
        lines.push(render_bottom_progress_bar(block_w, model.progress_ratio()));
        if pausing {
            lines.push(String::new());
            lines.push(format!(
                    "   {ACCENT}Pausing after current file…{RESET}  {MUTED}(ctrl+c again to exit now){RESET}"
                ));
        } else if show_hint {
            lines.push(String::new());
            lines.push(format!(
                    "   {ACCENT}ctrl+c{RESET} {MUTED}pause & save progress{RESET}  {MUTED}·{RESET}  {ACCENT}2x ctrl+c{RESET} {MUTED}exit now{RESET}"
                ));
        }
        (lines, block_w)
    };

    let mut drawn_lines = 0usize;
    let mut out = std::io::stdout();
    let (frame0, _) = render_full(&model, model.started, cols, false, key_rx.is_some());
    if alt_screen.is_some() {
        let w = existing_writer.as_deref_mut().unwrap_or(&mut local_writer);
        w.paint_centered(&frame0, rows, cols);
    } else {
        redraw_progress(&mut out, &frame0, &mut drawn_lines);
    }

    let (tx, rx) = mpsc::channel::<MigrationPhase>();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_worker = Arc::clone(&cancel);
    let src_owned = src.to_path_buf();
    let dst_owned = dst.to_path_buf();
    let worker = std::thread::Builder::new()
        .name("abyss-migrate".into())
        .spawn(move || {
            identity::migrate_legacy_home_resumable(
                &src_owned,
                &dst_owned,
                dry_run,
                resume,
                &cancel_worker,
                &mut |phase| {
                    let _ = tx.send(phase);
                },
            )
            .map_err(|e| match e {
                Error::Cancelled => PAUSED_MARKER.to_string(),
                other => other.to_string(),
            })
        });

    let worker = match worker {
        Ok(w) => w,
        Err(e) => {
            let err = e.to_string();
            model.mark_failed(err.clone());
            let now = Instant::now();
            let (final_lines, bw) = render_full(&model, now, cols, false, false);
            return (
                Err(err),
                final_lines,
                model.started.elapsed().as_secs_f32(),
                bw,
                false,
            );
        }
    };

    // Strict 100ms wall-clock render cadence keeps the spinner completely steady
    // during both rapid file-copy bursts and quiet SQLite backups.
    let tick = Duration::from_millis(100);
    let mut next_tick = Instant::now() + tick;
    let mut pausing = false;
    let mut ctrl_c_count = 0usize;

    loop {
        if let Some(t) = alt_screen {
            let (r, c) = t.size();
            rows = r as usize;
            cols = c as usize;
        }
        if abyssalengine::platform::shutdown_requested() && !pausing {
            pausing = true;
            ctrl_c_count = ctrl_c_count.max(2);
            cancel.store(true, Ordering::Release);
        }
        if let Some(krx) = key_rx {
            while let Ok(key) = krx.try_recv() {
                if matches!(key, Key::Ctrl('c')) {
                    ctrl_c_count += 1;
                    pausing = true;
                    cancel.store(true, Ordering::Release);
                }
            }
        }
        let wait = next_tick.saturating_duration_since(Instant::now());
        match rx.recv_timeout(wait) {
            Ok(phase) => {
                model.apply(phase);
                while let Ok(next) = rx.try_recv() {
                    model.apply(next);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        let now = Instant::now();
        if now >= next_tick {
            let (lines, _) = render_full(&model, now, cols, pausing, key_rx.is_some());
            if alt_screen.is_some() {
                let w = existing_writer.as_deref_mut().unwrap_or(&mut local_writer);
                w.paint_centered(&lines, rows, cols);
            } else {
                redraw_progress(&mut out, &lines, &mut drawn_lines);
            }
            while next_tick <= now {
                next_tick += tick;
            }
        }
    }

    let result = worker
        .join()
        .map_err(|_| "migration worker thread panicked".to_string())
        .and_then(|r| r);

    let done_at = Instant::now();
    match &result {
        Ok(_) => model.apply_at(MigrationPhase::Done, done_at),
        Err(e) if e == PAUSED_MARKER => {}
        Err(err) => model.mark_failed(err.clone()),
    }
    let elapsed = done_at
        .saturating_duration_since(model.started)
        .as_secs_f32();
    let (final_lines, block_w) = render_full(&model, done_at, cols, false, false);
    if alt_screen.is_some() {
        let w = existing_writer.unwrap_or(&mut local_writer);
        w.paint_centered(&final_lines, rows, cols);
    } else {
        redraw_progress(&mut out, &final_lines, &mut drawn_lines);
        let _ = write!(out, "\x1b[?25h");
        let _ = out.flush();
    }
    (result, final_lines, elapsed, block_w, ctrl_c_count >= 2)
}

/// Keep failure text short and single-line so it never widens the centered
/// migration block or wraps over the progress bar. The full cause remains in
/// the underlying error for logs/diagnostics.
fn short_migration_failure(err: &str) -> String {
    let lower = err.to_ascii_lowercase();
    if lower.contains("still active") {
        let who = if lower.contains("abyssal") && !lower.contains("rune") {
            "Abyssal"
        } else {
            "Rune"
        };
        let session = err
            .split('#')
            .nth(1)
            .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
            .filter(|id| !id.is_empty());
        return match session {
            Some(id) => format!("{who} still active (#{id}); close it and retry."),
            None => format!("{who} still active; close it and retry."),
        };
    }
    if lower.contains("already contains abyssal data") {
        return "Destination already contains Abyssal data.".into();
    }
    if lower.contains("foreign directory") {
        return "Destination is a foreign directory.".into();
    }
    if lower.contains("must be separate") {
        return "Source and destination must be separate.".into();
    }
    if lower.contains("does not look like") {
        return "Legacy Rune data folder is invalid.".into();
    }
    let first = err.lines().next().unwrap_or("Migration failed");
    let clean = first
        .trim()
        .strip_prefix("invalid:")
        .map(str::trim)
        .unwrap_or(first.trim());
    ansi::truncate(clean, 60)
}

fn migration_failure_notice(err: &str, block_w: usize) -> String {
    let max_msg = block_w.saturating_sub(4).max(24);
    let mut message = short_migration_failure(err);
    if ansi::width(&message) > max_msg {
        message = ansi::truncate(&message, max_msg);
    }
    cli_ui::notice(Badge::Fail, &message, true)
}

fn format_scrollback_receipt(
    final_lines: &[String],
    result: &Result<MigrationReport, String>,
    elapsed: f32,
) -> String {
    let mut out = String::with_capacity(2048);
    match result {
        Ok(rep) => {
            out.push('\n');
            for line in final_lines {
                out.push_str(line);
                out.push('\n');
            }
            out.push('\n');
            out.push_str(&format_receipt(rep, elapsed));
        }
        Err(err) => {
            let lower = err.to_ascii_lowercase();
            let more = if lower.contains("already contains abyssal data") {
                Some("Compare or merge safely with: abyss -migrate --check")
            } else if lower.contains("still active") {
                Some("Close the active process and retry: abyss -migrate")
            } else if lower.contains("foreign directory")
                || lower.contains("does not look like")
                || lower.contains("must be separate")
            {
                None
            } else {
                Some("Retry anytime with: abyss -migrate")
            };
            out.push('\n');
            out.push_str(&cli_ui::error_block(
                "migration failed",
                &short_migration_failure(err),
                &[],
                None,
                None,
                Some(("Safety", "Your original Rune folder was not modified.")),
                more,
                true,
            ));
        }
    }
    out
}

fn print_scrollback_receipt(
    final_lines: &[String],
    result: &Result<MigrationReport, String>,
    elapsed: f32,
) {
    let text = format_scrollback_receipt(final_lines, result, elapsed);
    match result {
        Ok(_) => print!("{text}"),
        Err(_) => eprint!("{text}"),
    }
}

fn redraw_progress(out: &mut impl Write, lines: &[String], drawn_lines: &mut usize) {
    let mut buf = String::with_capacity(1024);
    if *drawn_lines > 0 {
        buf.push_str(&format!("\x1b[{}A\r", *drawn_lines));
    }
    for line in lines {
        buf.push_str(&format!("{CLEAR_LINE}{line}\n"));
    }
    let _ = out.write_all(buf.as_bytes());
    let _ = out.flush();
    *drawn_lines = lines.len();
}

fn format_receipt(rep: &MigrationReport, elapsed: f32) -> String {
    let title = if rep.dry_run { "Preview" } else { "Summary" };
    let mut out = String::with_capacity(512);
    // No duplicate full-width rule line: the 100% progress bar right above already separates sections.
    out.push_str(&format!("{ACCENT}{BOLD}{title}{RESET}\n"));
    out.push_str(&format!(
        "{}\n",
        cli_ui::kv("Sessions", &rep.sessions_migrated.to_string(), 18, true)
    ));
    out.push_str(&format!(
        "{}\n",
        cli_ui::kv("Files copied", &rep.files_copied.to_string(), 18, true)
    ));
    out.push_str(&format!(
        "{}\n",
        cli_ui::kv(
            "Config",
            if rep.config_migrated {
                "abyssal.toml migrated"
            } else {
                "none"
            },
            18,
            true,
        )
    ));
    out.push_str(&format!(
        "{}\n",
        cli_ui::kv(
            "Credentials",
            if rep.dry_run {
                "checked on live run"
            } else if rep.secrets_verified {
                "verified (SHA-256)"
            } else {
                "not present"
            },
            18,
            true,
        )
    ));
    out.push_str(&format!(
        "{}\n",
        cli_ui::kv(
            "Browser profiles",
            &format!("{} renamed", rep.browser_profiles_renamed),
            18,
            true,
        )
    ));
    out.push_str(&format!(
        "{}\n\n",
        cli_ui::kv("Elapsed", &format!("{elapsed:.1}s"), 18, true)
    ));
    let msg = if rep.dry_run {
        "Dry run complete. Nothing was written or modified."
    } else {
        "Migration complete. Original Rune data stayed untouched."
    };
    out.push_str(&format!("{}\n", cli_ui::notice(Badge::Ok, msg, true)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn prompt_screen_is_centered_borderless_with_logo_flow_and_stepped_selection() {
        let info = MigrationCheck {
            source: PathBuf::from("/home/user/.rune"),
            destination: PathBuf::from("/home/user/.atoryn/abyssal"),
            legacy_profile: "rune".into(),
            legacy_valid: true,
            destination_initialized: false,
            destination_empty_skeleton: false,
            dismissal_marked: false,
            destination_foreign: false,
            session_count: 756,
            has_config: true,
            has_vault: true,
            has_browser_profiles: true,
            source_locks: None,
            destination_locks: None,
            diff: None,
            incomplete_migration: None,
        };
        let state = LegacyBannerState {
            theme: Some("amber".into()),
            model: Some("provider/custom-model".into()),
            mode: Some("auto".into()),
            thinking: false,
            effort: None,
        };
        let opts = [
            (
                "Migrate now",
                "Copy data safely into Abyssal (Recommended)",
                MigrateOutcome::Migrated,
            ),
            (
                "Skip for now",
                "Open empty and ask again next launch",
                MigrateOutcome::Skipped,
            ),
            (
                "Start fresh",
                "Stay empty and stop asking at startup",
                MigrateOutcome::Dismissed,
            ),
        ];
        let lines = render_prompt_screen(&info, &state, "~/Project/Demo", &opts, 0, 120);
        let plain: String = lines
            .iter()
            .map(|l| ansi::plain(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(plain.contains("Abyssal CLI"));
        assert!(plain.contains("provider/custom-model"));
        assert!(plain.contains("Auto"));
        assert!(plain.contains("~/Project/Demo"));
        assert!(plain.contains("❯") && plain.contains("─"));
        assert!(!plain.contains('▶'));
        assert!(!plain.contains('╭') && !plain.contains('╰'));
        assert!(plain.contains("   ↑/↓ move") && plain.contains("esc exit"));

        let hero_w = lines.iter().take(8).map(|l| ansi::width(l)).max().unwrap();
        for line in lines.iter().skip(8) {
            assert!(
                ansi::width(line) <= hero_w,
                "line wider than hero ({} > {hero_w}): {}",
                ansi::width(line),
                ansi::plain(line)
            );
        }

        let sel_line = lines
            .iter()
            .map(|l| ansi::plain(l))
            .find(|l| l.starts_with("› Migrate now"))
            .unwrap();
        let unsel_line = lines
            .iter()
            .map(|l| ansi::plain(l))
            .find(|l| l.starts_with("  Skip for now"))
            .unwrap();
        let sel_col = ansi::width(&sel_line[..sel_line.find("Copy data").unwrap()]);
        let unsel_col = ansi::width(&unsel_line[..unsel_line.find("Open empty").unwrap()]);
        assert_eq!(sel_col, unsel_col + 3);
    }

    #[test]
    fn bottom_progress_bar_matches_hero_width_and_per_stage_timers_freeze() {
        let bar = ansi::plain(&render_bottom_progress_bar(69, 0.5));
        assert!(
            bar.contains('━') && bar.contains('─') && bar.contains("50%") && !bar.contains('s')
        );
        assert_eq!(
            ansi::width(&bar),
            69,
            "bar must match invisible hero width: {bar}"
        );
        let done_bar = ansi::plain(&render_bottom_progress_bar(69, 1.0));
        assert!(done_bar.contains("100%") && !done_bar.contains('─') && !done_bar.contains('s'));
        assert_eq!(ansi::width(&done_bar), 69);

        assert_eq!(ansi::width("❯"), 1);
        let flow = ansi::plain(&render_path_flow("~/.rune", "~/.atoryn/abyssal", 69));
        assert!(
            flow.contains("~/.rune")
                && flow.contains("~/.atoryn/abyssal")
                && flow.contains('❯')
                && !flow.contains('━')
        );
        assert_eq!(ansi::width(&flow), 69);

        // Wall-clock spinner rotates smoothly every 100ms regardless of event count.
        assert_ne!(
            spinner_at(Duration::from_millis(0)),
            spinner_at(Duration::from_millis(100))
        );
        assert_eq!(
            spinner_at(Duration::from_millis(0)),
            spinner_at(Duration::from_millis(1000))
        );

        let mut m = ProgressModel::new(false);
        let t0 = m.started;
        m.apply_at(
            MigrationPhase::Scanned {
                total_files: 100,
                total_sessions: 12,
            },
            t0 + Duration::from_millis(500),
        );
        m.apply_at(
            MigrationPhase::Copying {
                done_files: 20,
                total_files: 100,
                current_item: "projects".into(),
            },
            t0 + Duration::from_millis(1700),
        );
        m.apply_at(
            MigrationPhase::CopyDone { copied_files: 80 },
            t0 + Duration::from_millis(1800),
        );
        m.apply_at(
            MigrationPhase::BrowserProfilesStarting { total_files: 20 },
            t0 + Duration::from_millis(1850),
        );
        // Empty detail timer must NOT carry a stray leading `· `.
        m.stages[2].detail.clear();
        let bp_empty = ansi::plain(&m.render_stage_lines(t0 + Duration::from_millis(2350), 69)[2]);
        assert!(
            bp_empty.ends_with("  0.5s") && !bp_empty.contains("· 0.5s"),
            "got: {bp_empty}"
        );
        m.apply_at(
            MigrationPhase::BrowserProfilesDone { renamed: 0 },
            t0 + Duration::from_millis(2400),
        );
        assert_eq!(m.stages[1].state, StageState::Done);
        assert_eq!(m.stages[2].state, StageState::Done);
        // Frozen stage 0 timer stays 0.5s even as wall clock advances to 4.0s.
        let stage_lines_mid = m.render_stage_lines(t0 + Duration::from_millis(4000), 69);
        assert!(ansi::plain(&stage_lines_mid[0]).ends_with("· 0.5s"));
        assert!(ansi::plain(&stage_lines_mid[1]).ends_with("· 1.3s"));
        assert!(ansi::plain(&stage_lines_mid[2]).ends_with("· 0.6s"));

        m.apply_at(MigrationPhase::Done, t0 + Duration::from_millis(5000));
        assert_eq!(m.progress_ratio(), 1.0);
        assert!(m.stages.iter().all(|s| s.state == StageState::Done));
        let stage_lines_done = m.render_stage_lines(t0 + Duration::from_millis(9000), 69);
        assert!(ansi::plain(&stage_lines_done[0]).ends_with("· 0.5s"));
        assert!(ansi::plain(&stage_lines_done[5]).contains("verified & finalized"));
        assert!(ansi::plain(&stage_lines_done[5]).ends_with("· 0.0s"));

        // Summary header has NO redundant full-width horizontal rule line.
        let rep = MigrationReport {
            source: PathBuf::from("/home/u/.rune"),
            destination: PathBuf::from("/home/u/.atoryn/abyssal"),
            sessions_migrated: 12,
            files_copied: 100,
            config_migrated: true,
            db_migrated: true,
            secrets_verified: true,
            browser_profiles_renamed: 0,
            dry_run: false,
        };
        let receipt = ansi::plain(&format_receipt(&rep, 5.0));
        assert!(receipt.starts_with("Summary\n"));
        assert!(!receipt.contains("────────"));
    }

    #[test]
    fn active_lock_prompt_offers_force_stop_and_exit() {
        let info = MigrationCheck {
            source: PathBuf::from("/home/u/.rune"),
            destination: PathBuf::from("/home/u/.atoryn/abyssal"),
            legacy_profile: "rune".into(),
            legacy_valid: true,
            destination_initialized: false,
            destination_empty_skeleton: true,
            dismissal_marked: false,
            destination_foreign: false,
            session_count: 2,
            has_config: true,
            has_vault: false,
            has_browser_profiles: false,
            source_locks: Some(identity::ActiveLocks {
                lifecycle: true,
                session_ids: vec![956],
                ..Default::default()
            }),
            destination_locks: None,
            diff: None,
            incomplete_migration: None,
        };
        assert!(locks_busy(&info));
        let lines = ansi::plain(&render_lock_prompt(&info, None, 0, 100).join("\n"));
        assert!(lines.contains("Active processes detected"), "{lines}");
        assert!(lines.contains("Force-stop and retry"), "{lines}");
        assert!(lines.contains("Exit"), "{lines}");
        assert!(lines.contains("#956"), "{lines}");
    }

    #[test]
    fn migration_failure_notice_is_one_short_line_that_keeps_the_block_centered() {
        let long = "invalid: legacy Rune is still active (session #983); close Rune and retry `abyss -migrate` (nothing was modified)";
        let notice = migration_failure_notice(long, 69);
        let plain = ansi::plain(&notice);
        assert!(!plain.contains('\n'), "{plain}");
        assert!(
            ansi::width(&notice) <= 69,
            "failure notice must not widen the 69-column centered block: width={} {plain}",
            ansi::width(&notice)
        );
        assert!(plain.contains("Rune still active (#983)"), "{plain}");
        assert!(plain.contains("close it and retry"), "{plain}");
        assert!(!plain.contains("nothing was modified"), "{plain}");

        let generic = migration_failure_notice(
            "invalid: something unexpectedly long that would otherwise span the whole terminal width and break centering completely",
            69,
        );
        assert!(ansi::width(&generic) <= 69, "{}", ansi::plain(&generic));
        assert!(!ansi::plain(&generic).contains('\n'));

        let many = migration_failure_notice(
            "invalid: legacy Rune is still active (sessions #985, #986, #987, #988, #989, #990 (+14 more)); close Rune and retry `abyss -migrate` (nothing was modified)",
            69,
        );
        let many_plain = ansi::plain(&many);
        assert!(!many_plain.contains('\n'), "{many_plain}");
        assert!(ansi::width(&many) <= 69, "{many_plain}");
        assert!(
            many_plain.contains("Rune still active (#985)"),
            "{many_plain}"
        );
    }

    #[test]
    fn failure_receipt_shows_real_cause_and_contextual_hint() {
        let already = ansi::plain(&format_scrollback_receipt(
            &[],
            &Err("destination `/home/u/.atoryn/abyssal` already contains Abyssal data".into()),
            0.2,
        ));
        assert!(
            already.contains("already contains Abyssal data"),
            "{already}"
        );
        assert!(already.contains("abyss -migrate --check"), "{already}");
        assert!(!already.contains("Retry anytime"), "{already}");

        let foreign = ansi::plain(&format_scrollback_receipt(
            &[],
            &Err("refusing to migrate into foreign directory `/tmp/x`".into()),
            0.1,
        ));
        assert!(foreign.contains("foreign directory"), "{foreign}");
        assert!(!foreign.contains("Retry anytime"), "{foreign}");

        let locked = ansi::plain(&format_scrollback_receipt(
            &[],
            &Err("legacy Rune is still active (session #956)".into()),
            0.1,
        ));
        assert!(locked.contains("#956"), "{locked}");
        assert!(locked.contains("Close the active process"), "{locked}");
    }

    #[test]
    fn drain_stale_keys_consumes_late_escape_before_returning() {
        let (tx, rx) = mpsc::channel();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            let _ = tx.send(Key::Esc);
            std::thread::sleep(Duration::from_millis(120));
            let _ = tx.send(Key::Enter);
        });
        assert!(drain_stale_keys(&rx, Duration::from_millis(80)));
        assert_eq!(rx.recv_timeout(Duration::from_millis(200)), Ok(Key::Enter));
        sender.join().unwrap();
    }
}
