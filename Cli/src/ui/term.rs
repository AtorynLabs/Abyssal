//! The terminal itself: raw mode, the alternate screen, and putting both back.
//!
//! When the terminal is taken and given back is decided here; how is the
//! platform's (`platform::ConsoleMode`, `console_size`, the resize watch) —
//! four `ioctl`s and a `termios` struct on Linux, hand-written for the same
//! reason the rest of this workspace is: a crate for it would bring a
//! dependency tree to save fifty lines.
//!
//! # Why the alternate screen
//!
//! A split view — transcript on the left, the selected step's detail on the
//! right — cannot be drawn inline: the right column would have to be re-drawn
//! next to scrollback the program no longer owns. So Abyssal takes the whole screen
//! and keeps its own scrollback, and gives the terminal back exactly as it found
//! it on the way out. The cost is honest and known: the conversation is not left
//! in the terminal's buffer afterwards, so the last lines are re-printed on exit.
//!
//! # Restoration is a `Drop`, not a line at the end
//!
//! A terminal left in raw mode with the cursor hidden is a broken shell, and the
//! ways out of a program are many: a return, a `?`, a panic. `Drop` covers all
//! of them. The panic hook covers the one case `Drop` cannot — a panic while the
//! screen is mid-frame, where the message would otherwise be painted over.

use std::io::Write;
use std::sync::atomic::{AtomicU16, Ordering};

use abyssalengine::platform::{self, ConsoleMode, Typed};

static COLS: AtomicU16 = AtomicU16::new(80);
static ROWS: AtomicU16 = AtomicU16::new(24);
#[cfg(not(test))]
static EMOJI_PROBED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// How long the terminal is given to answer the background-colour query.
/// Long enough for a slow ssh hop, short enough that a terminal which will never
/// answer does not hold the first frame back noticeably.
/// Where a terminal that answers nothing and has no `COLORFGBG` is assumed to
/// be. Dark, because nearly all of them are.
const FALLBACK_BG: super::ansi::Rgb = super::ansi::Rgb(17, 19, 26);

pub struct Term {
    original: ConsoleMode,
}

/// The line discipline the user's shell had, kept where a panic hook can
/// reach it: the hook runs before the unwind that would drop the [`Term`],
/// and a message written to a terminal still in raw mode (`OPOST` off)
/// staircases across the screen.
static SAVED: std::sync::Mutex<Option<ConsoleMode>> = std::sync::Mutex::new(None);

fn saved() -> std::sync::MutexGuard<'static, Option<ConsoleMode>> {
    SAVED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Term {
    /// Take the terminal: raw mode, alternate screen, paste and — unless the
    /// user turned it off — mouse reporting.
    pub fn enter(mouse: bool) -> std::io::Result<Term> {
        let original = ConsoleMode::current()?;
        // Every key as it is pressed, Ctrl-C and Ctrl-S included: keystrokes
        // this program answers. `Typed::Keep` (TCSADRAIN), never `Discard`:
        // what was typed before this point — ahead of a start, or across the
        // `exec` of a handover — is the person's, and the reader takes it like
        // any other key.
        original.raw().apply(Typed::Keep)?;

        platform::watch_console_resize();
        refresh_size();

        // Before a single byte is drawn, and while this is the only thing
        // reading stdin: the answer decides every colour on the screen, and a
        // palette that arrives mid-session would repaint half a frame. Anything
        // the user typed while the terminal was thinking comes back with it and
        // is handed to the key decoder rather than eaten.
        if !super::theme::is_installed() {
            if super::input::reader_started() {
                super::theme::install(super::theme::from_env().unwrap_or(FALLBACK_BG));
            } else {
                let (background, typed) = super::theme::probe(
                    super::runtime_configuration().number("ui.color_probe_timeout") as i32,
                );
                super::theme::install(
                    background
                        .or_else(super::theme::from_env)
                        .unwrap_or(FALLBACK_BG),
                );
                super::input::feed(typed);
            }
        }

        let mut out = std::io::stdout();
        // Alternate screen, cursor hidden, bracketed paste, auto-wrap off.
        out.write_all(b"\x1b[?1049h\x1b[?25l\x1b[?2004h\x1b[?7l")?;
        #[cfg(not(test))]
        if abyssalengine::platform::OS != abyssalengine::platform::Os::Windows
            && is_tty()
            && std::env::var("TERM").unwrap_or_default() != "dumb"
        {
            // Push Kitty keyboard protocol (disambiguate + report event types:
            // press/repeat/release) so held Esc/Ctrl+C/Enter are distinguishable
            // from deliberate double-taps without guessing. Also request xterm
            // modifyOtherKeys level 2 for terminals (WezTerm default, xterm)
            // that keep Kitty keyboard protocol opt-in/disabled: modified Enter
            // then arrives as ESC[27;2;13~ and still breaks the line.
            out.write_all(b"\x1b[>3u\x1b[>4;2m")?;
            if !super::input::reader_started() && !EMOJI_PROBED.swap(true, Ordering::AcqRel) {
                let (vs16_widens, modern_wide, typed) = probe_emoji_widths(&mut out);
                super::ansi::set_emoji_widths(vs16_widens, modern_wide);
                if !typed.is_empty() {
                    super::input::feed(typed);
                }
            }
        }
        out.flush()?;
        set_mouse(mouse);
        *saved() = Some(original);
        Ok(Term { original })
    }

    /// Rows and columns, refreshed if the window changed since the last check.
    pub fn size(&self) -> (u16, u16) {
        if platform::take_console_resized() {
            refresh_size();
        }
        (ROWS.load(Ordering::Relaxed), COLS.load(Ordering::Relaxed))
    }

    /// Whether the window changed, without consuming the flag's effect on size.
    pub fn resized(&self) -> bool {
        platform::console_resized()
    }
}

/// Currently detected terminal columns.
pub fn cols() -> usize {
    COLS.load(Ordering::Relaxed) as usize
}

/// Query the live console dimensions `(rows, cols)`, updating the cached
/// atomics when the OS reports them. Non-fullscreen CLI commands never call
/// `Term::enter`, so without this they stayed stuck at the 80×24 default.
pub fn query_size() -> (usize, usize) {
    refresh_size();
    (
        ROWS.load(Ordering::Relaxed).max(1) as usize,
        COLS.load(Ordering::Relaxed).max(1) as usize,
    )
}

/// Ask for the mouse, or hand it back.
///
/// # The two states, and what each one costs
///
/// **On** is `?1002h` (press, release, and motion while a button is held) and
/// `?1006h` (coordinates beyond column 223). Motion without a pressed button is
/// not requested. Abyssal owns drag selection in this state, so a drag can select
/// while an ordinary click still opens a step.
///
/// **Off** is `?1007h`, alternate scroll, which asks the terminal to send arrow
/// keys when the wheel turns. The wheel still scrolls, nothing else is
/// reported, and selection works with a plain drag.
///
/// Called at start-up and again whenever the setting is changed, so the choice
/// takes effect in the session that made it rather than the next one.
pub fn set_mouse(on: bool) {
    // The console window of Windows is told by its own mode, not by these.
    abyssalengine::platform::console_mouse(on);
    let mut out = std::io::stdout();
    let _ = out.write_all(if on {
        b"\x1b[?1007l\x1b[?1000l\x1b[?1002h\x1b[?1006h" as &[u8]
    } else {
        b"\x1b[?1000l\x1b[?1002l\x1b[?1006l\x1b[?1007h"
    });
    let _ = out.flush();
}

/// Everything this program asked the terminal for, switched back off.
///
/// One constant, used by the ordinary exit and by the panic hook, because a
/// crash that leaves the mouse reporting turns the user's shell into a stream of
/// escape codes — the worst possible moment to have got this list wrong twice.
const RELEASE: &[u8] =
    b"\x1b[<u\x1b[>4;0m\x1b[0 q\x1b[?1000l\x1b[?1002l\x1b[?1006l\x1b[?1007l\x1b[?2004l\x1b[?2026l\x1b[?25h\x1b[?7h\x1b[?1049l";

#[cfg(test)]
thread_local! {
    static COPIED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(super) fn take_copies() -> Vec<String> {
    COPIED.with(|copies| std::mem::take(&mut *copies.borrow_mut()))
}

/// Put selected text on the system clipboard where supported, and send OSC 52
/// to reach the terminal's clipboard too, including the person's end of SSH.
pub fn copy(text: &str) {
    if text.is_empty() {
        return;
    }
    #[cfg(test)]
    {
        COPIED.with(|copies| copies.borrow_mut().push(text.to_owned()));
    }
    #[cfg(not(test))]
    abyssalengine::platform::set_clipboard(text);
    #[cfg(not(test))]
    let encoded = abyssalengine::media::base64(text.as_bytes());
    #[cfg(not(test))]
    let mut out = std::io::stdout();
    #[cfg(not(test))]
    let _ = write!(out, "\x1b]52;c;{encoded}\x07");
    #[cfg(not(test))]
    let _ = out.flush();
}

impl Term {
    /// Give the terminal to the process this one is about to `exec` into: the
    /// line discipline goes back to how the user's shell left it (the next
    /// process records it as its own original), but the alternate screen stays
    /// up, so the shell's scrollback never flashes between the two frames.
    #[cfg(not(test))]
    pub fn hand_over(self) {
        *saved() = None;
        // Keys typed and not yet read stay in the terminal for the next build
        // (TCSADRAIN keeps them; TCSAFLUSH threw them away).
        let _ = self.original.apply(Typed::Keep);
        std::mem::forget(self);
    }

    /// Test builds have no real terminal to hand over; this keeps the
    /// auto-update code compiling under cfg(test).
    #[cfg(test)]
    pub fn hand_over(self) {}
}

impl Drop for Term {
    fn drop(&mut self) {
        *saved() = None;
        let mut out = std::io::stdout();
        let _ = out.write_all(RELEASE);
        let _ = out.flush();
        let _ = self.original.apply(Typed::Discard);
    }
}

fn refresh_size() {
    if let Some((rows, cols)) = platform::console_size() {
        COLS.store(cols, Ordering::Relaxed);
        ROWS.store(rows.max(1), Ordering::Relaxed);
    }
}

/// Whether a panic should give the terminal back: only one that is going to end
/// the process, which is an uncaught panic on the thread that owns the screen.
/// A panic the engine catches costs one failed tool call and the window carries
/// on — tearing the screen down under it would leave a running program on a
/// dead terminal; and a panic on a helper thread leaves the screen standing.
fn ends_the_process(contained: bool, on_main_thread: bool) -> bool {
    on_main_thread && !contained
}

/// Put the terminal back before a panic message is printed.
///
/// Without this a crash paints its backtrace onto the alternate screen, which is
/// then torn down — so the user sees a shell that has gone strange and no reason
/// why. And with the line discipline still raw, the message itself would
/// staircase. Installed once, at start.
pub fn guard_panics() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let main = std::thread::current().name() == Some("main");
        if ends_the_process(abyssalengine::panic::contained(), main) {
            let mut out = std::io::stdout();
            let _ = out.write_all(RELEASE);
            let _ = out.flush();
            if let Some(original) = saved().take() {
                let _ = original.apply(Typed::Discard);
            }
        }
        previous(info);
    }));
}

/// Keep the person's typing out of a screen the program redraws in place
/// (`abyss -p`, the spinners, `-doctor`): echo off for as long as this lives,
/// everything else the shell's own. Typed keys stay in the buffer, and Ctrl-C
/// still interrupts. Restoring is the `Drop`, so a panic gives the shell its
/// echo back.
///
/// Two ways back, matching the full screen's own two moments:
/// [`Quiet::enter`] restores with `Keep` — an in-program pause (a spinner
/// ending) leaves typed keys for whoever reads next; [`Quiet::enter_discarding`]
/// ends the run (`-p`, `-doctor`) and discards what was never read, exactly as
/// `ui::term::Term` hands its terminal back: keys typed at a batch report are
/// not the shell's to run.
pub struct Quiet {
    original: ConsoleMode,
    discard: bool,
}

impl Quiet {
    /// Echo off; on drop, typed keys stay for the next reader.
    pub fn enter() -> std::io::Result<Quiet> {
        let original = ConsoleMode::current()?;
        original.without_echo().apply(Typed::Keep)?;
        Ok(Quiet {
            original,
            discard: false,
        })
    }

    /// Echo off; on drop, typed keys nobody read are discarded — the end of a
    /// batch run, where the shell must not inherit them.
    pub fn enter_discarding() -> std::io::Result<Quiet> {
        let mut quiet = Quiet::enter()?;
        quiet.discard = true;
        Ok(quiet)
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        let typed = if self.discard {
            Typed::Discard
        } else {
            Typed::Keep
        };
        let _ = self.original.apply(typed);
    }
}

/// Take the terminal, or say plainly why it could not be taken.
pub fn enter_or_report(mouse: bool) -> Result<Term, String> {
    Term::enter(mouse).map_err(|e| format!("could not take the terminal: {e}"))
}

/// Hold a finished one-shot screen (`abyss -p`) until the person lets it go.
///
/// Raw mode without the alternate screen: the answer above stays exactly where
/// it is, only the keys stop echoing. `q`, `esc` or `ctrl-c` ends the wait;
/// every other key is ignored, and a terminal that cannot go raw ends it at
/// once — a screen nobody can dismiss must not trap a shell.
pub fn wait_close_key() {
    use std::io::Read;
    let Ok(original) = ConsoleMode::current() else {
        return;
    };
    if original.raw().apply(Typed::Keep).is_err() {
        return;
    }
    let mut key = [0u8; 1];
    let mut input = std::io::stdin();
    loop {
        match input.read(&mut key) {
            Ok(0) | Err(_) => break,
            Ok(_) if matches!(key[0], b'q' | 0x1b | 0x03) => break,
            Ok(_) => {}
        }
    }
    let _ = original.apply(Typed::Keep);
}

/// Probe the terminal's rendered cell widths for VS16 (`U+2139+U+FE0F`) and
/// modern emoji (`U+1F6D1`) using CPR (`ESC [ 6 n`) with a timeout bounded to
/// `ui.color_probe_timeout` (clamped 80–250 ms) so SSH/xterm.js hops respond cleanly.
/// Always clears the scratch line even on timeout. Returns
/// `(vs16_widens, modern_wide, leftover_typed_bytes)`.
#[cfg(not(test))]
fn probe_emoji_widths(out: &mut std::io::Stdout) -> (bool, bool, Vec<u8>) {
    let ms = super::runtime_configuration()
        .number("ui.color_probe_timeout")
        .clamp(80, 250);
    let timeout = std::time::Duration::from_millis(ms);
    let mut leftover = Vec::new();
    let measure =
        |sample: &str, out: &mut std::io::Stdout, leftover: &mut Vec<u8>| -> Option<usize> {
            // Drain any stale CPR before starting the next measurement so a late
            // answer from a timed-out probe cannot desync start_col/end_col.
            while let Some((_, start, end)) = take_cpr(leftover) {
                leftover.drain(start..end);
            }
            let result = (|| -> Option<usize> {
                out.write_all(b"\r\x1b[K\x1b[6n").ok()?;
                out.flush().ok()?;
                let start_col = read_cpr_col(leftover, timeout)?;
                out.write_all(sample.as_bytes()).ok()?;
                out.write_all(b"\x1b[6n").ok()?;
                out.flush().ok()?;
                let end_col = read_cpr_col(leftover, timeout)?;
                Some(end_col.saturating_sub(start_col))
            })();
            let _ = out.write_all(b"\r\x1b[K");
            let _ = out.flush();
            result
        };
    let vs16_widens = match measure("\u{2139}\u{fe0f}", out, &mut leftover) {
        Some(1) => false,
        Some(2) => true,
        _ => true,
    };
    let modern_wide = match measure("\u{1f6d1}", out, &mut leftover) {
        Some(1) => false,
        Some(2) => true,
        _ => true,
    };
    (vs16_widens, modern_wide, leftover)
}

#[cfg(not(test))]
fn read_cpr_col(buf: &mut Vec<u8>, timeout: std::time::Duration) -> Option<usize> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some((col, start, end)) = take_cpr(buf) {
            buf.drain(start..end);
            return Some(col);
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() || !platform::wait_stdin(Some(left), None) {
            return None;
        }
        let mut chunk = [0u8; 128];
        let n = match platform::read_stdin(&mut chunk) {
            Ok(n) if n > 0 => n,
            _ => return None,
        };
        buf.extend_from_slice(&chunk[..n]);
    }
}

#[cfg(not(test))]
fn take_cpr(bytes: &[u8]) -> Option<(usize, usize, usize)> {
    let mut i = 0;
    while i + 3 < bytes.len() {
        if bytes[i] == 0x1b && bytes[i + 1] == b'[' {
            let body = &bytes[i + 2..];
            if let Some(rel_end) = body.iter().position(|&b| b == b'R') {
                let params = std::str::from_utf8(&body[..rel_end]).ok()?;
                if let Some((_, col_s)) = params.split_once(';') {
                    if let Ok(col) = col_s.parse::<usize>() {
                        return Some((col, i, i + 2 + rel_end + 1));
                    }
                }
            }
        }
        i += 1;
    }
    None
}

/// Whether stdin and stdout are both a terminal. A pipe gets the protocol host,
/// never a screen full of escape codes.
pub fn is_tty() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// The person's clock now, as seconds since 1970.
fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Current local time formatted as "HH:MM".
pub fn now_hm() -> String {
    platform::local_time(now_secs())
        .map(|t| format!("{:02}:{:02}", t.hour, t.minute))
        .unwrap_or_default()
}

/// Convert epoch milliseconds to local "HH:MM:SS".
pub fn epoch_hms(epoch_ms: i64) -> String {
    platform::local_time(epoch_ms / 1000)
        .map(|t| format!("{:02}:{:02}:{:02}", t.hour, t.minute, t.second))
        .unwrap_or_default()
}

/// Convert epoch milliseconds to local "HH:MM".
pub fn epoch_hm(epoch_ms: i64) -> String {
    platform::local_time(epoch_ms / 1000)
        .map(|t| format!("{:02}:{:02}", t.hour, t.minute))
        .unwrap_or_default()
}

/// Convert epoch milliseconds to local "YYYY-MM-DD HH:MM" (year, month, day, hour, minute).
pub fn epoch_ymd_hm(epoch_ms: i64) -> String {
    platform::local_time(epoch_ms / 1000)
        .map(|t| {
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}",
                t.year, t.month, t.day, t.hour, t.minute
            )
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_panic_that_ends_the_process_gives_the_terminal_back() {
        assert!(ends_the_process(false, true));
        assert!(
            !ends_the_process(true, true),
            "a caught panic: the window goes on"
        );
        assert!(
            !ends_the_process(false, false),
            "a helper thread: the screen stands"
        );
        assert!(!ends_the_process(true, false));
    }
}
