//! Footer notices are blocking: one notice owns the footer for its lifetime
//! (default 8s), and anything that arrives meanwhile waits in a FIFO queue.
//! When the queue drains, one waiting notice is shown as-is; two or more are
//! summarized by level (`info`, `warning`, `error`) with a pointer to `/logs`,
//! where every queued notice is recorded. A retry shortens the current notice
//! just enough to keep the retry visible before its next attempt, using the
//! actual retry wait so a custom `retry.initial_delay` stays respected.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use abyssalengine::proto::{LogEntry, LogLevel};

/// The only three footer/log levels. `sub_agent` is a log source, never a
/// status level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NoticeLevel {
    Info,
    Warning,
    Error,
}

#[derive(Clone)]
struct Notice {
    text: String,
    level: NoticeLevel,
    source: &'static str,
}

#[derive(Default)]
pub(super) struct State {
    queue: VecDeque<Notice>,
    deadline: Option<Instant>,
    retry_at: Option<Instant>,
    /// When the retry status last received a fresh update. A live countdown
    /// emits repeatedly, so its lifetime restarts on every update; a stalled
    /// single notice still expires after `ui.status_lifetime`.
    retry_seen_at: Option<Instant>,
    /// The current retry cycle (the engine's monotonic `total`) and the latest
    /// wait value. Deadline adjustment uses the cycle's first wait, not every
    /// decreasing countdown tick.
    retry_total: Option<u32>,
    retry_wait: Option<Duration>,
    paused_at: Option<Instant>,
    /// How this window came to show its session (a live update, a
    /// reconnect), and when that was said. The session view the transition
    /// brings starts the footer anew; this notice is the reason for that
    /// view, not one of the obsolete notices it drops.
    transition: Option<(String, Instant)>,
}

#[derive(Clone, Copy)]
struct Timing {
    lifetime: Duration,
    contested: Duration,
}

impl Timing {
    fn current() -> Self {
        let config = super::runtime_configuration();
        Self {
            lifetime: config.duration("ui.status_lifetime"),
            contested: config.duration("ui.status_replace_lifetime"),
        }
    }

    /// How long a blocking notice may stay when a retry is already waiting.
    /// With the defaults (`L=8s`, `M=3s`), a 3s retry gives 3s (floor), a 6s
    /// retry gives 4s, and a 12s+ retry leaves the notice at 8s.
    fn retry_budget(&self, wait: Option<Duration>) -> Duration {
        let max = self.lifetime.max(self.contested);
        let min = self.contested.min(max);
        match wait {
            Some(wait) => (wait.saturating_mul(2) / 3).clamp(min, max),
            None => min,
        }
    }
}

impl super::App {
    pub(super) fn footer_text(&self) -> Option<&str> {
        self.status
            .as_deref()
            .or(self.retry_status.as_deref())
            .or(self.compact_status.as_deref())
            .or((self.compacting.is_some() || self.pending_compact)
                .then_some("Compacting session history · Esc 2x to cancel compact"))
    }

    pub(super) fn confirmation_status(&self, now: Instant) -> Option<&'static str> {
        let config = super::runtime_configuration();
        if self.compact_stop_armed
            && (self.compacting.is_some() || self.pending_compact)
            && self.compact_stop_armed_at.is_some_and(|at| {
                now.saturating_duration_since(at) < config.duration("ui.stop_lifetime")
            })
        {
            return Some("press esc again to cancel compact");
        }
        if self.stop_armed
            && self.working()
            && self.stop_armed_at.is_some_and(|at| {
                now.saturating_duration_since(at) < config.duration("ui.stop_lifetime")
            })
        {
            return Some("press esc again to stop");
        }
        if self.questions.as_ref().is_some_and(|state| {
            state.esc_armed
                && state.esc_armed_at.is_some_and(|at| {
                    now.saturating_duration_since(at) < config.duration("ui.stop_lifetime")
                })
        }) {
            return Some("press esc again to cancel");
        }
        if self.quit_armed
            && self.quit_armed_at.is_some_and(|at| {
                now.saturating_duration_since(at) < config.duration("ui.quit_lifetime")
            })
        {
            return Some(if self.working() {
                if self.viewing_sub_agent.is_some() {
                    "press ctrl+c again to leave Abyssal · esc to return"
                } else {
                    "press ctrl+c again to leave Abyssal · esc twice to stop AI"
                }
            } else {
                "press ctrl+c again to leave"
            });
        }
        None
    }

    fn footer_covered(&self, now: Instant) -> bool {
        self.confirmation_status(now).is_some() || super::undo::countdown(self).is_some()
    }

    pub fn note(&mut self, text: impl Into<String>) {
        let text = text.into();
        let now = Instant::now();
        let timing = Timing::current();
        let covered = self.footer_covered(now);
        self.note_at_level(text.clone(), now, timing, covered, NoticeLevel::Info, "ui");
        // Settings draws its full frame with no footer: carry the same status
        // into the page's own notice area, or it would expire unseen while
        // preferences are open (owner, 2026-12-20).
        if self.panel == super::Panel::Settings {
            super::settings::carry(self, &text);
        }
    }

    pub(super) fn note_with_level(&mut self, text: String, level: NoticeLevel) {
        let now = Instant::now();
        let timing = Timing::current();
        let covered = self.footer_covered(now);
        self.note_at_level(text, now, timing, covered, level, "ui");
    }

    /// The final-response metrics hint. It is a blocking notice with a yellow
    /// `[HINT]` prefix and is also recorded in `/logs`.
    pub(super) fn note_hint(&mut self, turn: i64) {
        let text = format!(
            "[HINT] Click \"✾ Worked for...\" to view CacheIn/CacheWrite usage for turn {turn}"
        );
        let now = Instant::now();
        let timing = Timing::current();
        let covered = self.footer_covered(now);
        self.footer_tick_at(now, timing, covered);
        self.record_footer_log(&text, NoticeLevel::Info, "hint");
        let notice = Notice {
            text,
            level: NoticeLevel::Info,
            source: "hint",
        };
        if !covered && self.status.is_none() {
            self.footer.paused_at = None;
            self.show_notice(notice, now, timing);
        } else {
            self.footer.queue.push_back(notice);
            if covered {
                self.footer.paused_at.get_or_insert(now);
            }
        }
    }

    /// Say how this window came to show its session. Shown now, and again
    /// once the session view this transition brings has reset the footer,
    /// while the notice is still within its readable lifetime.
    pub(super) fn note_transition(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.footer.transition = Some((text.clone(), Instant::now()));
        self.note(text);
    }

    /// A session view rebuilds what the window shows: the notices, waiting
    /// notices and timings of the state it replaces are obsolete. The notice
    /// of the transition that brought the view is not, while it is young.
    pub(super) fn reset_footer_for_view(&mut self) {
        let now = Instant::now();
        let timing = Timing::current();
        let transition = self.footer.transition.take();
        self.clear_status();
        self.footer = State::default();
        if let Some((text, at)) = transition {
            if now.saturating_duration_since(at) < timing.lifetime {
                self.note_at(text, now, timing, self.footer_covered(now));
            }
        }
    }

    pub(super) fn note_control(&mut self, text: impl Into<String>) {
        let text = text.into();
        let now = Instant::now();
        let timing = Timing::current();
        self.clear_visible_status();
        self.footer.paused_at = None;
        self.footer.retry_at = None;
        self.show_notice(
            Notice {
                text,
                level: NoticeLevel::Info,
                source: "ui",
            },
            now,
            timing,
        );
    }

    pub(super) fn clear_visible_status(&mut self) {
        self.status = None;
        self.status_at = None;
        self.footer.deadline = None;
    }

    pub fn clear_status(&mut self) {
        self.clear_visible_status();
        self.footer.queue.clear();
    }

    pub(super) fn clear_matching_status(&mut self, prefix: &str) {
        if self.status.as_ref().is_some_and(|s| s.starts_with(prefix)) {
            self.clear_visible_status();
        }
        self.footer
            .queue
            .retain(|notice| !notice.text.starts_with(prefix));
    }

    fn show_notice(&mut self, notice: Notice, now: Instant, timing: Timing) {
        let mut deadline = now + timing.lifetime;
        if self.retry_status.is_some() {
            if let Some(wait) = self.footer.retry_wait {
                deadline = deadline.min(now + timing.retry_budget(Some(wait)));
            }
        }
        self.status = Some(notice.text);
        self.status_at = Some(now);
        self.footer.deadline = Some(deadline);
        self.footer.retry_at = None;
    }

    fn record_footer_log(&mut self, text: &str, level: NoticeLevel, source: &str) {
        if level != NoticeLevel::Info {
            return;
        }
        let entry = LogEntry {
            at: abyssalengine::store::now_ms(),
            level: LogLevel::Info,
            source: source.to_string(),
            code: if source == "hint" { "hint" } else { "status" }.to_string(),
            message: text.to_string(),
            turn: (self.active_turn > 0).then_some(self.active_turn),
            detail: None,
        };
        if self.footer_logs.last() != Some(&entry) {
            self.footer_logs.push(entry.clone());
            let overflow = self.footer_logs.len().saturating_sub(super::LOG_LINES);
            if overflow > 0 {
                self.footer_logs.drain(..overflow);
            }
        }
        self.push_log_entry(entry);
    }

    fn note_at(&mut self, text: String, now: Instant, timing: Timing, covered: bool) {
        self.note_at_level(text, now, timing, covered, NoticeLevel::Info, "ui");
    }

    #[allow(clippy::too_many_arguments)]
    fn note_at_level(
        &mut self,
        text: String,
        now: Instant,
        timing: Timing,
        covered: bool,
        level: NoticeLevel,
        source: &'static str,
    ) {
        self.footer_tick_at(now, timing, covered);
        if self.status.as_deref() == Some(text.as_str()) {
            return;
        }
        let notice = Notice {
            text,
            level,
            source,
        };
        self.record_footer_log(&notice.text, notice.level, notice.source);
        if !covered && self.status.is_none() {
            self.show_notice(notice, now, timing);
        } else {
            self.footer.queue.push_back(notice);
        }
        if covered {
            self.footer.paused_at.get_or_insert(now);
        }
    }

    /// Test helper for older tests that only care about the latest notice a
    /// command produced: expose the last queued notice directly. FIFO and
    /// aggregation behavior are covered by footer's own tick-based tests.
    #[cfg(test)]
    pub(super) fn show_waiting_status_for_test(&mut self) {
        if self.footer.queue.is_empty() {
            return;
        }
        let now = Instant::now();
        let timing = Timing::current();
        let last = self.footer.queue.pop_back().unwrap();
        self.footer.queue.clear();
        self.footer.paused_at = None;
        self.show_notice(last, now, timing);
    }

    pub(super) fn set_retry_status(&mut self, text: Option<String>) {
        self.set_retry_wait(text, None, None);
    }

    pub(super) fn set_retry_wait(
        &mut self,
        text: Option<String>,
        wait: Option<Duration>,
        cycle: Option<u32>,
    ) {
        let now = Instant::now();
        self.retry_at_wait(text, now, wait, cycle);
        self.tick_footer(now);
    }

    fn retry_at_wait(
        &mut self,
        text: Option<String>,
        now: Instant,
        wait: Option<Duration>,
        cycle: Option<u32>,
    ) {
        let was_some = self.retry_status.is_some();
        let cycle_changed = match (cycle, self.footer.retry_total) {
            (Some(a), Some(b)) => a != b,
            (Some(_), None) => true,
            (None, _) => !was_some,
        };
        let new_cycle = text.is_some() && (!was_some || cycle_changed);
        if text.is_some() {
            if self.retry_status.is_none() && self.status.is_none() {
                self.footer.retry_at = Some(now);
            }
            self.footer.retry_seen_at = Some(now);
            self.footer.retry_wait = wait;
            if new_cycle && self.status.is_some() {
                let timing = Timing::current();
                let start = self.status_at.unwrap_or(now);
                let budget = timing.retry_budget(wait);
                let current = self.footer.deadline.unwrap_or(start + timing.lifetime);
                self.footer.deadline = Some(current.min(start + budget));
            }
            if cycle.is_some() {
                self.footer.retry_total = cycle;
            }
        } else {
            self.footer.retry_at = None;
            self.footer.retry_seen_at = None;
            self.footer.retry_total = None;
            self.footer.retry_wait = None;
        }
        self.retry_status = text;
        if self.retry_status.is_none() {
            self.footer.retry_at = None;
            self.footer.retry_seen_at = None;
            self.footer.retry_total = None;
            self.footer.retry_wait = None;
        }
    }

    pub(super) fn tick_footer(&mut self, now: Instant) -> bool {
        self.footer_tick_at(now, Timing::current(), self.footer_covered(now))
    }

    fn footer_tick_at(&mut self, now: Instant, timing: Timing, covered: bool) -> bool {
        if covered {
            self.footer.paused_at.get_or_insert(now);
            return false;
        }
        if let Some(paused) = self.footer.paused_at.take() {
            let paused_for = now.saturating_duration_since(paused);
            self.status_at = self.status_at.map(|at| at + paused_for);
            self.footer.deadline = self.footer.deadline.map(|at| at + paused_for);
            self.footer.retry_at = self.footer.retry_at.map(|at| at + paused_for);
            self.footer.retry_seen_at = self.footer.retry_seen_at.map(|at| at + paused_for);
        }
        let before = self.footer_text().map(str::to_owned);
        if self.retry_status.is_none() {
            self.footer.retry_at = None;
            self.footer.retry_seen_at = None;
            self.footer.retry_total = None;
            self.footer.retry_wait = None;
        }
        if self.status.is_some() {
            let deadline = match (self.footer.deadline, self.status_at) {
                (Some(deadline), Some(start)) => Some(deadline.min(start + timing.lifetime)),
                (Some(deadline), None) => Some(deadline),
                (None, Some(start)) => Some(start + timing.lifetime),
                (None, None) => None,
            };
            if deadline.is_some_and(|at| now >= at) {
                self.status = None;
                self.status_at = None;
                self.footer.deadline = None;
                // A retry that waited behind a notice starts its own visible
                // lifetime now, so a long single wait is not expired unseen.
                if self.retry_status.is_some() {
                    self.footer.retry_seen_at = Some(now);
                }
            }
        }
        if self.status.is_none() {
            if self.retry_status.is_some() {
                let seen = *self.footer.retry_seen_at.get_or_insert(now);
                if now.saturating_duration_since(seen) >= timing.lifetime {
                    self.retry_status = None;
                    self.footer.retry_at = None;
                    self.footer.retry_seen_at = None;
                    self.footer.retry_total = None;
                    self.footer.retry_wait = None;
                }
            }
            if self.retry_status.is_none() && !self.footer.queue.is_empty() {
                self.show_next_queued(now, timing);
            }
        }
        before.as_deref() != self.footer_text()
    }

    fn show_next_queued(&mut self, now: Instant, timing: Timing) {
        if self.footer.queue.len() == 1 {
            let notice = self.footer.queue.pop_front().unwrap();
            self.show_notice(notice, now, timing);
            return;
        }
        let mut info = 0usize;
        let mut warnings = 0usize;
        let mut errors = 0usize;
        for notice in self.footer.queue.drain(..) {
            match notice.level {
                NoticeLevel::Info => info += 1,
                NoticeLevel::Warning => warnings += 1,
                NoticeLevel::Error => errors += 1,
            }
        }
        let text = aggregate_text(info, warnings, errors);
        self.show_notice(
            Notice {
                text,
                level: NoticeLevel::Info,
                source: "ui",
            },
            now,
            timing,
        );
    }
}

fn aggregate_text(info: usize, warnings: usize, errors: usize) -> String {
    let mut parts = Vec::with_capacity(3);
    if info > 0 {
        parts.push(format!("{info} info"));
    }
    if warnings > 0 {
        parts.push(format!(
            "{warnings} {}",
            if warnings == 1 { "warning" } else { "warnings" }
        ));
    }
    if errors > 0 {
        parts.push(format!(
            "{errors} {}",
            if errors == 1 { "error" } else { "errors" }
        ));
    }
    format!("{} · open /logs to read all", parts.join(" · "))
}

#[cfg(test)]
mod tests {
    use super::*;
    const TIMING: Timing = Timing {
        lifetime: Duration::from_secs(8),
        contested: Duration::from_secs(3),
    };

    fn log_entry(level: LogLevel, source: &str, message: &str) -> LogEntry {
        LogEntry {
            at: 0,
            level,
            source: source.into(),
            code: "test".into(),
            message: message.into(),
            turn: Some(1),
            detail: None,
        }
    }

    #[test]
    fn blocking_notice_lasts_eight_seconds_and_single_queued_notice_waits() {
        let now = Instant::now();
        let mut app = crate::ui::App::for_test();
        app.note_at("first".into(), now, TIMING, false);
        app.note_at("second".into(), now + Duration::from_secs(1), TIMING, false);
        app.footer_tick_at(now + Duration::from_secs(7), TIMING, false);
        assert_eq!(app.footer_text(), Some("first"));
        app.footer_tick_at(now + Duration::from_secs(8), TIMING, false);
        assert_eq!(app.footer_text(), Some("second"));
        app.footer_tick_at(now + Duration::from_secs(15), TIMING, false);
        assert_eq!(app.footer_text(), Some("second"));
        app.footer_tick_at(now + Duration::from_secs(16), TIMING, false);
        assert_eq!(app.footer_text(), None);
    }

    #[test]
    fn multiple_queued_notices_aggregate_by_level_with_pluralization() {
        let now = Instant::now();
        let mut app = crate::ui::App::for_test();
        app.note_at("visible".into(), now, TIMING, false);
        app.note_at_level(
            "info one".into(),
            now + Duration::from_secs(1),
            TIMING,
            false,
            NoticeLevel::Info,
            "ui",
        );
        app.note_at_level(
            "info two".into(),
            now + Duration::from_secs(1),
            TIMING,
            false,
            NoticeLevel::Info,
            "ui",
        );
        app.note_at_level(
            "warn one".into(),
            now + Duration::from_secs(1),
            TIMING,
            false,
            NoticeLevel::Warning,
            "ui",
        );
        app.note_at_level(
            "error one".into(),
            now + Duration::from_secs(1),
            TIMING,
            false,
            NoticeLevel::Error,
            "ui",
        );
        app.footer_tick_at(now + Duration::from_secs(8), TIMING, false);
        assert_eq!(
            app.footer_text(),
            Some("2 info · 1 warning · 1 error · open /logs to read all")
        );
        app.footer_tick_at(now + Duration::from_secs(16), TIMING, false);
        assert_eq!(app.footer_text(), None);

        app.note_at("visible two".into(), now, TIMING, false);
        app.note_at_level(
            "warn a".into(),
            now,
            TIMING,
            false,
            NoticeLevel::Warning,
            "ui",
        );
        app.note_at_level(
            "warn b".into(),
            now,
            TIMING,
            false,
            NoticeLevel::Warning,
            "ui",
        );
        app.note_at_level(
            "error a".into(),
            now,
            TIMING,
            false,
            NoticeLevel::Error,
            "ui",
        );
        app.note_at_level(
            "error b".into(),
            now,
            TIMING,
            false,
            NoticeLevel::Error,
            "ui",
        );
        app.footer_tick_at(now + Duration::from_secs(8), TIMING, false);
        assert_eq!(
            app.footer_text(),
            Some("2 warnings · 2 errors · open /logs to read all")
        );
    }

    #[test]
    fn queued_notices_are_recorded_in_logs_without_duplicating_warnings() {
        let mut app = crate::ui::App::for_test();
        app.active_turn = 4;
        app.note("visible");
        app.note("queued info");
        app.log(log_entry(LogLevel::Warn, "mcp", "warning queued"));
        app.note_hint(4);
        let messages: Vec<(LogLevel, String, String)> = app
            .logs
            .iter()
            .map(|e| (e.level, e.source.clone(), e.message.clone()))
            .collect();
        assert!(
            messages
                .iter()
                .any(|(l, s, m)| *l == LogLevel::Info && s == "ui" && m == "queued info"),
            "{messages:?}"
        );
        assert_eq!(
            messages
                .iter()
                .filter(|(l, _, m)| *l == LogLevel::Warn && m == "warning queued")
                .count(),
            1,
            "engine warning must not be duplicated as info: {messages:?}"
        );
        assert!(
            messages.iter().any(|(l, s, m)| *l == LogLevel::Info
                && s == "hint"
                && m.contains("[HINT]")
                && m.contains("turn 4")),
            "{messages:?}"
        );
        // Point 10: [HINT] must join the FIFO queue instead of clobbering an active notice.
        assert_eq!(app.footer_text(), Some("visible"));
        assert!(
            app.footer
                .queue
                .iter()
                .any(|n| n.text.contains("[HINT]") && n.text.contains("turn 4")),
            "expected [HINT] queued in FIFO"
        );
    }

    #[test]
    fn final_response_shows_hint_with_turn_number_and_logs_it() {
        let mut app = crate::ui::App::for_test();
        app.busy = true;
        app.active_turn = 3;
        app.turn_tok_in = 1_200;
        app.turn_tok_out = 450;
        app.on_event(abyssalengine::proto::Event::Done {
            session: app.session.unwrap(),
            turn: 3,
            stop: abyssalengine::proto::StopReason::End,
        });
        assert_eq!(
            app.footer_text(),
            Some("[HINT] Click \"✾ Worked for...\" to view CacheIn/CacheWrite usage for turn 3")
        );
        assert!(app.logs.iter().any(|entry| entry.level == LogLevel::Info
            && entry.source == "hint"
            && entry.message.contains("turn 3")));

        // No metrics -> no misleading hint.
        let mut empty = crate::ui::App::for_test();
        empty.busy = true;
        empty.on_event(abyssalengine::proto::Event::Done {
            session: empty.session.unwrap(),
            turn: 1,
            stop: abyssalengine::proto::StopReason::End,
        });
        assert_eq!(empty.footer_text(), None);
    }

    #[test]
    fn logs_reload_merges_footer_notices_with_engine_entries() {
        let mut app = crate::ui::App::for_test();
        app.note_hint(5);
        app.awaiting.insert(999, crate::ui::Awaiting::Logs);
        app.on_ack(
            999,
            true,
            None,
            Some(serde_json::json!({
                "entries": [log_entry(LogLevel::Info, "usage", "engine line")]
            })),
        );
        assert!(app
            .logs
            .iter()
            .any(|entry| entry.source == "usage" && entry.message == "engine line"));
        assert!(app
            .logs
            .iter()
            .any(|entry| entry.source == "hint" && entry.message.contains("usage for turn 5")));
        assert_eq!(
            app.logs
                .iter()
                .filter(|entry| entry.source == "hint")
                .count(),
            1,
            "footer log must not be duplicated by reload"
        );
    }

    #[test]
    fn retry_shortens_blocking_notice_by_two_thirds_with_three_second_floor() {
        for (wait, expected) in [(3u64, 3u64), (6, 4), (9, 6), (12, 8)] {
            let now = Instant::now();
            let mut app = crate::ui::App::for_test();
            app.note_at("notice".into(), now, TIMING, false);
            app.retry_at_wait(
                Some("retrying".into()),
                now,
                Some(Duration::from_secs(wait)),
                Some(1),
            );
            app.footer_tick_at(
                now + Duration::from_secs(expected) - Duration::from_millis(1),
                TIMING,
                false,
            );
            assert_eq!(
                app.footer_text(),
                Some("notice"),
                "wait {wait}s should still block before {expected}s"
            );
            app.footer_tick_at(now + Duration::from_secs(expected), TIMING, false);
            assert_eq!(
                app.footer_text(),
                Some("retrying"),
                "wait {wait}s should yield at {expected}s"
            );
        }
    }

    #[test]
    fn retry_countdown_ticks_do_not_shrink_the_initial_wait_deadline() {
        let now = Instant::now();
        let mut app = crate::ui::App::for_test();
        app.note_at("notice".into(), now, TIMING, false);
        app.retry_at_wait(
            Some("retrying in 6s".into()),
            now,
            Some(Duration::from_secs(6)),
            Some(7),
        );
        app.footer_tick_at(now + Duration::from_secs(1), TIMING, false);
        app.retry_at_wait(
            Some("retrying in 3s".into()),
            now + Duration::from_secs(1),
            Some(Duration::from_secs(3)),
            Some(7),
        );
        app.footer_tick_at(now + Duration::from_millis(3999), TIMING, false);
        assert_eq!(app.footer_text(), Some("notice"));
        app.footer_tick_at(now + Duration::from_secs(4), TIMING, false);
        assert_eq!(app.footer_text(), Some("retrying in 3s"));
    }

    #[test]
    fn retry_shows_immediately_when_notice_already_passed_the_budget_and_queue_waits() {
        let now = Instant::now();
        let mut app = crate::ui::App::for_test();
        app.note_at("notice".into(), now, TIMING, false);
        app.note_at("queued".into(), now + Duration::from_secs(1), TIMING, false);
        app.footer_tick_at(now + Duration::from_secs(5), TIMING, false);
        app.retry_at_wait(
            Some("retrying".into()),
            now + Duration::from_secs(5),
            Some(Duration::from_secs(3)),
            Some(2),
        );
        app.footer_tick_at(now + Duration::from_secs(5), TIMING, false);
        assert_eq!(app.footer_text(), Some("retrying"));
        app.footer_tick_at(now + Duration::from_secs(6), TIMING, false);
        assert_eq!(
            app.footer_text(),
            Some("retrying"),
            "queued notices wait until the retry clears"
        );
        app.retry_at_wait(None, now + Duration::from_secs(6), None, None);
        app.footer_tick_at(now + Duration::from_secs(6), TIMING, false);
        assert_eq!(app.footer_text(), Some("queued"));
    }

    #[test]
    fn confirmations_pause_blocking_notice_and_retry_timer() {
        let now = Instant::now();
        let mut app = crate::ui::App::for_test();
        app.note_at("notice".into(), now, TIMING, false);
        app.footer_tick_at(now + Duration::from_secs(1), TIMING, true);
        app.retry_at_wait(
            Some("retry in 2s".into()),
            now + Duration::from_secs(3),
            Some(Duration::from_secs(3)),
            Some(1),
        );
        app.footer_tick_at(now + Duration::from_secs(4), TIMING, false);
        assert_eq!(app.footer_text(), Some("notice"));
        // Paused for 3s: notice had 1s visible before pause, then 2s left
        // after uncovering -> expires at now+7; wait budget 3s from start
        // gives now+3 before pause -> now+6 after pause.
        app.footer_tick_at(now + Duration::from_secs(6), TIMING, false);
        assert_eq!(app.footer_text(), Some("retry in 2s"));
    }

    #[test]
    fn streamed_chunks_do_not_clear_a_readable_notice_or_armed_confirmation() {
        let mut app = crate::ui::App::for_test();
        app.busy = true;
        app.note("read this notice");
        let at = app.status_at;
        app.stop_armed = true;
        app.stop_armed_at = Some(Instant::now());
        app.on_event(abyssalengine::proto::Event::Thinking {
            session: app.session.unwrap(),
            delta: "thinking".into(),
        });
        app.on_event(abyssalengine::proto::Event::Text {
            session: app.session.unwrap(),
            delta: "answer".into(),
        });
        assert_eq!(app.status.as_deref(), Some("read this notice"));
        assert_eq!(app.status_at, at);
        assert_eq!(
            app.confirmation_status(Instant::now()),
            Some("press esc again to stop")
        );
    }

    #[test]
    fn covered_notice_waits_until_uncovered_then_lasts_full_lifetime() {
        let now = Instant::now();
        let mut app = crate::ui::App::for_test();
        app.note_at(
            "hidden update".into(),
            now + Duration::from_secs(4),
            TIMING,
            true,
        );
        app.footer_tick_at(now + Duration::from_secs(7), TIMING, false);
        assert_eq!(app.footer_text(), Some("hidden update"));
        app.footer_tick_at(now + Duration::from_secs(14), TIMING, false);
        assert_eq!(app.footer_text(), Some("hidden update"));
        app.footer_tick_at(now + Duration::from_secs(15), TIMING, false);
        assert!(app.footer_text().is_none());
    }

    fn view(app: &crate::ui::App) -> serde_json::Value {
        serde_json::json!({
            "session": app.session.unwrap(),
            "history": [],
            "toolcalls": [],
            "live": {"first_turn": null, "events": []},
        })
    }

    /// 0.9.9 regression: a window taken over by a live update said "Abyssal CLI
    /// updated to … (live)." and the session view applied right after wiped it
    /// before any frame showed it (AbyssalLoaderPTY "the new build's window drawn").
    #[test]
    fn a_transition_notice_survives_the_session_view_it_brings() {
        let mut app = crate::ui::App::for_test();
        app.note_transition("Abyssal CLI updated to v9.9.9 (live).");
        let view = view(&app);
        app.apply_view(&view);
        assert_eq!(
            app.footer_text(),
            Some("Abyssal CLI updated to v9.9.9 (live).")
        );
        // It was the reason for that one view: a later view does not bring it back.
        app.clear_status();
        app.apply_view(&view);
        assert_eq!(app.footer_text(), None);
    }

    /// What 0.9.9 meant by resetting the footer on a view still holds: an
    /// ordinary notice of the replaced state, and one waiting behind it, go.
    #[test]
    fn a_session_view_still_drops_obsolete_notices() {
        let mut app = crate::ui::App::for_test();
        app.note("stopped");
        app.note("waiting behind it");
        let view = view(&app);
        app.apply_view(&view);
        assert_eq!(app.footer_text(), None);
        assert!(app.footer.queue.is_empty());
    }

    /// A view that arrives after the notice had its whole readable life does
    /// not show it again: it is no longer news.
    #[test]
    fn an_old_transition_notice_is_not_shown_again() {
        let mut app = crate::ui::App::for_test();
        app.note_transition("Updated Abyssal engine is active; session reconnected.");
        let said = Instant::now() - Timing::current().lifetime;
        app.footer.transition.as_mut().unwrap().1 = said;
        let view = view(&app);
        app.apply_view(&view);
        assert_eq!(app.footer_text(), None);
    }

    #[test]
    fn clear_matching_status_selectively_clears_matching_notices() {
        let mut app = crate::ui::App::for_test();
        app.note("Switching mode to auto…");
        assert_eq!(app.footer_text(), Some("Switching mode to auto…"));
        app.clear_matching_status("Switching mode");
        assert_eq!(app.footer_text(), None);

        // Does not clear an unrelated status
        app.note("Theme: Violet");
        app.clear_matching_status("Switching mode");
        assert_eq!(app.footer_text(), Some("Theme: Violet"));

        // Clears a matching queued notice without dropping the visible notice
        app.note("Switching mode to full…");
        assert_eq!(app.footer_text(), Some("Theme: Violet"));
        assert!(!app.footer.queue.is_empty());
        app.clear_matching_status("Switching mode");
        assert_eq!(app.footer_text(), Some("Theme: Violet"));
        assert!(app.footer.queue.is_empty());
    }

    #[test]
    fn live_retry_countdown_longer_than_lifetime_does_not_flicker_to_default() {
        let now = Instant::now();
        let mut app = crate::ui::App::for_test();
        app.retry_at_wait(
            Some("retrying in 15s".into()),
            now,
            Some(Duration::from_secs(15)),
            Some(1),
        );
        app.footer_tick_at(now, TIMING, false);
        for second in 1..=14 {
            let at = now + Duration::from_secs(second);
            app.retry_at_wait(
                Some(format!("retrying in {}s", 15 - second)),
                at,
                Some(Duration::from_secs(15 - second)),
                Some(1),
            );
            app.footer_tick_at(at, TIMING, false);
            assert!(
                app.footer_text()
                    .is_some_and(|s| s.starts_with("retrying in")),
                "second {second}: {:?}",
                app.footer_text()
            );
        }
        // Once the countdown stops updating, the fallback expiry still applies.
        let stopped = now + Duration::from_secs(14);
        app.footer_tick_at(stopped + TIMING.lifetime, TIMING, false);
        assert_eq!(app.footer_text(), None);
    }

    #[test]
    fn stalled_or_timeout_retry_notice_times_out_and_clears() {
        let now = Instant::now();
        let mut app = crate::ui::App::for_test();
        app.retry_at_wait(
            Some("Stream stalled (30s without data) — attempt 1 of 3".into()),
            now,
            None,
            None,
        );
        app.footer_tick_at(now, TIMING, false);
        assert_eq!(
            app.footer_text(),
            Some("Stream stalled (30s without data) — attempt 1 of 3")
        );
        app.footer_tick_at(now + Duration::from_secs(7), TIMING, false);
        assert_eq!(
            app.footer_text(),
            Some("Stream stalled (30s without data) — attempt 1 of 3")
        );
        // After lifetime (8s), unopposed retry status must cleanly expire
        app.footer_tick_at(now + Duration::from_secs(8), TIMING, false);
        assert_eq!(app.footer_text(), None);
    }

    #[test]
    fn retry_log_sources_skip_footer_toast_and_keep_persistent_compact_hint() {
        let mut app = crate::ui::App::for_test();
        app.retry_status = Some("Retrying (1/3) in 2s".into());
        for source in ["retry", "compact_retry", "title_retry", "classifier_retry"] {
            app.log(log_entry(LogLevel::Warn, source, "HTTP 429 rate limited"));
        }
        assert_eq!(
            app.status, None,
            "retry log warnings must not overwrite footer status with toast"
        );
        assert_eq!(
            app.logs.len(),
            4,
            "retry warnings must still appear in /logs"
        );
        app.log(log_entry(LogLevel::Warn, "sub_agent:sa_1", "HTTP 429 busy"));
        assert_eq!(
            app.status, None,
            "sub-agent warning must not preempt active Orchestrator retry_status"
        );
        app.retry_status = None;
        app.compacting = Some(Instant::now());
        assert_eq!(
            app.footer_text(),
            Some("Compacting session history · Esc 2x to cancel compact")
        );
    }
}
