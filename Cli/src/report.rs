//! What the non-interactive commands print.
//!
//! Dual-mode by design: minimalist, theme-aware typography on an interactive
//! TTY via [`crate::ui::cli_ui`], and clean, greppable plain text (or raw JSON
//! with `--json` / piped capabilities) when piped or run with `--no-color`.

use abyssalengine::Command;
use serde_json::{json, Value};

use crate::args::{SandboxCmd, Session, Storage};
use crate::driver::Driver;
use crate::ui::ansi::{self, ACCENT, BOLD, CODE, FAINT, MUTED, OK, REMOVED, RESET, TEXT, WARN};
use crate::ui::cli_ui::{self, Badge, TableCol};
use crate::ui::{banner, markdown, theme};

fn tint(colour: ansi::Ink, text: &str) -> String {
    if cli_ui::is_rich() {
        format!("{colour}{text}{RESET}")
    } else {
        text.to_string()
    }
}

fn dim(text: &str) -> String {
    tint(MUTED, text)
}

fn print_json(value: &Value) {
    let pretty = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    if cli_ui::is_rich() {
        println!("{}", cli_ui::highlight_code("json", &pretty, true));
    } else {
        println!("{pretty}");
    }
}

pub fn format_runtime_error(msg: &str) -> String {
    let rich =
        std::io::IsTerminal::is_terminal(&std::io::stderr()) && ansi::depth() != ansi::Depth::None;
    if rich {
        cli_ui::notice(Badge::Fail, msg, true)
    } else {
        format!("abyss: {msg}")
    }
}

// ---------------------------------------------------------------------------
// Version
// ---------------------------------------------------------------------------

fn display_target(target: &str) -> String {
    let parts: Vec<&str> = target.split('-').collect();
    if parts.len() >= 3 && parts[1] == "unknown" {
        format!("{}-{}", parts[0], parts[2..].join("-"))
    } else {
        target.to_string()
    }
}

pub fn version(check_update: bool, force_json: bool) {
    let ver = abyssalengine::DISPLAY_VERSION;
    let raw_target = env!("ABYSSAL_BUILD_TARGET");
    let target = display_target(raw_target);
    let commit = env!("ABYSSAL_GIT_COMMIT");
    let update = if check_update {
        let sp = cli_ui::InlineSpinner::start("Checking for updates…");
        let outcome = abyssalengine::net::version_check::check_latest(None);
        sp.stop();
        Some(outcome)
    } else {
        None
    };

    if force_json {
        let update_json = match update {
            Some(abyssalengine::net::version_check::CheckOutcome::Updated(rel)) => {
                let is_newer = rel.version != abyssalengine::VERSION;
                json!({
                    "state": if is_newer { "available" } else { "up-to-date" },
                    "latest": rel.display_label(),
                    "version": rel.version,
                    "channel": rel.channel,
                })
            }
            Some(abyssalengine::net::version_check::CheckOutcome::NotModified) => {
                json!({"state": "up-to-date"})
            }
            Some(abyssalengine::net::version_check::CheckOutcome::Unavailable) => {
                json!({"state": "unavailable"})
            }
            None => Value::Null,
        };
        print_json(&json!({
            "version": ver,
            "target": target.as_str(),
            "commit": commit,
            "update": update_json,
        }));
        return;
    }

    let rich = cli_ui::is_rich();
    if !rich {
        println!("abyss {ver} ({target} · {commit})");
        if let Some(outcome) = update {
            println!("update: {}", format_update_plain(&outcome));
        }
        return;
    }
    println!(
        "\n  {ACCENT}{BOLD}❯{RESET} {BOLD}{TEXT}abyss{RESET}  {OK}{ver}{RESET}  {MUTED}{target} · {commit}{RESET}\n  {MUTED}Atoryn Studio · local coding CLI{RESET}"
    );
    match update {
        Some(outcome) => match outcome {
            abyssalengine::net::version_check::CheckOutcome::Updated(rel) => {
                if rel.version != abyssalengine::VERSION {
                    println!(
                        "  {} {ACCENT}update available:{RESET} {TEXT}{}{RESET}",
                        Badge::Warn.styled(true),
                        rel.display_label()
                    );
                } else {
                    println!("  {} {MUTED}up to date{RESET}", Badge::Ok.styled(true));
                }
            }
            abyssalengine::net::version_check::CheckOutcome::NotModified => {
                println!("  {} {MUTED}up to date{RESET}", Badge::Ok.styled(true));
            }
            abyssalengine::net::version_check::CheckOutcome::Unavailable => {
                println!(
                    "  {} {MUTED}update check unavailable right now{RESET}",
                    Badge::Inactive.styled(true)
                );
            }
        },
        None => {
            println!("  {FAINT}update  check now: abyss -version --check-update{RESET}");
        }
    }
    println!();
}

fn format_update_plain(outcome: &abyssalengine::net::version_check::CheckOutcome) -> String {
    match outcome {
        abyssalengine::net::version_check::CheckOutcome::Updated(rel) => {
            if rel.version != abyssalengine::VERSION {
                format!("available {}", rel.display_label())
            } else {
                "up to date".into()
            }
        }
        abyssalengine::net::version_check::CheckOutcome::NotModified => "up to date".into(),
        abyssalengine::net::version_check::CheckOutcome::Unavailable => "unavailable".into(),
    }
}

// ---------------------------------------------------------------------------
// Layered Help (`-h`, `-h all`, `-<command> -h`)
// ---------------------------------------------------------------------------

const HELP_TOPICS: &[&str] = &[
    "all", "p", "session", "resume", "provider", "model", "settings", "config", "skills", "mcp",
    "tools", "storage", "sandbox", "doctor", "migrate", "version", "host",
];

pub fn help(topic: Option<&str>) -> Result<(), String> {
    let rich = cli_ui::is_rich();
    let width = cli_ui::cols();
    let rows = cli_ui::rows();
    match topic {
        None => {
            print!("{}", render_help_compact(width, rows, rich));
            Ok(())
        }
        Some("all") => {
            if rich {
                print!("{}", render_help_all_rich(width));
            } else {
                print!("{}", crate::args::USAGE);
            }
            Ok(())
        }
        Some(t) => match render_help_topic(t, width, rich) {
            Some(text) => {
                print!("{text}");
                Ok(())
            }
            None => {
                let dym = cli_ui::suggest(t, HELP_TOPICS, 3);
                let err_rich = std::io::IsTerminal::is_terminal(&std::io::stderr())
                    && ansi::depth() != ansi::Depth::None;
                eprint!(
                    "{}",
                    cli_ui::error_block(
                        "unknown help topic",
                        t,
                        &dym,
                        Some(&HELP_TOPICS.join(" ")),
                        None,
                        None,
                        Some("abyss -h"),
                        err_rich,
                    )
                );
                std::process::exit(2);
            }
        },
    }
}

fn help_row(
    cmd: &str,
    args_hint: &str,
    desc: &str,
    extra: &str,
    col_w: usize,
    rich: bool,
) -> String {
    let left_plain_w = ansi::width(cmd)
        + if args_hint.is_empty() {
            0
        } else {
            1 + ansi::width(args_hint)
        };
    let pad = col_w.saturating_sub(left_plain_w).max(2);
    let left = if rich {
        if args_hint.is_empty() {
            format!("{ACCENT}{cmd}{RESET}")
        } else {
            format!("{ACCENT}{cmd}{RESET} {CODE}{args_hint}{RESET}")
        }
    } else if args_hint.is_empty() {
        cmd.to_string()
    } else {
        format!("{cmd} {args_hint}")
    };
    let tail = if extra.is_empty() {
        String::new()
    } else {
        let desc_col = 34usize;
        let desc_pad = desc_col.saturating_sub(ansi::width(desc)).max(2);
        if rich {
            format!("{}{FAINT}{extra}{RESET}", " ".repeat(desc_pad))
        } else {
            format!("{}{extra}", " ".repeat(desc_pad))
        }
    };
    if rich {
        format!("  {left}{}{MUTED}{desc}{RESET}{tail}\n", " ".repeat(pad))
    } else {
        format!("  {left}{}{desc}{tail}\n", " ".repeat(pad))
    }
}

fn render_help_compact(width: usize, rows: usize, rich: bool) -> String {
    let mut out = String::new();
    let ver = abyssalengine::DISPLAY_VERSION;

    if rich && rows >= 40 && width >= 72 {
        let logo = banner::logo(theme::current_theme());
        let meta: [&str; 6] = [
            "",
            &format!("{BOLD}{TEXT}abyss{RESET}  {OK}{ver}{RESET}"),
            &format!("{MUTED}a local coding CLI that runs on this machine{RESET}"),
            "",
            &format!("{FAINT}abyss [dir]  ·  abyss -p \"…\"  ·  abyss -session{RESET}"),
            "",
        ];
        out.push('\n');
        for (idx, row) in logo.iter().enumerate() {
            let right = meta.get(idx).copied().unwrap_or("");
            if right.is_empty() {
                out.push_str(&format!("  {row}\n"));
            } else {
                out.push_str(&format!("  {row}   {right}\n"));
            }
        }
    } else if rich {
        out.push_str(&format!(
            "\n  {ACCENT}{BOLD}❯{RESET} {BOLD}{TEXT}abyss{RESET} {OK}{ver}{RESET} {FAINT}·{RESET} {MUTED}a local coding CLI that runs on this machine{RESET}\n"
        ));
    } else {
        out.push_str(&format!(
            "abyss {ver} — a local coding CLI that runs on this machine\n"
        ));
    }

    let col_w = 30usize.min(width.saturating_sub(32).max(20));

    out.push_str(&cli_ui::section("Start", width, rich));
    out.push('\n');
    out.push_str(&help_row(
        "abyss [dir]",
        "",
        "open the workspace here (or in dir)",
        "",
        col_w,
        rich,
    ));
    out.push_str(&help_row(
        "abyss -p",
        "\"fix the login bug\"",
        "run one prompt and exit",
        "",
        col_w,
        rich,
    ));
    out.push_str(&help_row(
        "abyss -session",
        "",
        "pick a session",
        "list · rename · remove",
        col_w,
        rich,
    ));
    out.push_str(&help_row(
        "abyss -resume",
        "<id>",
        "continue a session",
        "-branch <id>",
        col_w,
        rich,
    ));

    out.push_str(&cli_ui::section("Set up", width, rich));
    out.push('\n');
    out.push_str(&help_row(
        "abyss -provider",
        "",
        "connections & API keys",
        "list · add · key · test · …",
        col_w,
        rich,
    ));
    out.push_str(&help_row(
        "abyss -model",
        "",
        "choose the model",
        "list · set",
        col_w,
        rich,
    ));
    out.push_str(&help_row(
        "abyss -settings",
        "",
        "what is in force here",
        "change: -set k=v",
        col_w,
        rich,
    ));
    out.push_str(&help_row(
        "abyss -config",
        "",
        "global abyssal.toml",
        "show · check · explain · …",
        col_w,
        rich,
    ));
    out.push_str(&help_row(
        "abyss -migrate",
        "",
        "copy legacy ~/.rune data",
        "--check · --dry-run · --yes",
        col_w,
        rich,
    ));

    out.push_str(&cli_ui::section("Extend", width, rich));
    out.push('\n');
    out.push_str(&help_row(
        "abyss -skills",
        "",
        "manage skills",
        "list · show · install · …",
        col_w,
        rich,
    ));
    out.push_str(&help_row(
        "abyss -mcp",
        "",
        "manage MCP servers",
        "list · add · test · token · …",
        col_w,
        rich,
    ));

    out.push_str(&cli_ui::section("Inspect", width, rich));
    out.push('\n');
    if width >= 76 {
        let pair = |c1: &str, d1: &str, c2: &str, d2: &str| {
            let half = (cli_ui::inner_width(width) / 2).max(34);
            let left_plain = ansi::width(c1) + 2 + ansi::width(d1);
            let pad = half.saturating_sub(left_plain).max(2);
            if rich {
                format!(
                    "  {ACCENT}{c1}{RESET}  {MUTED}{d1}{RESET}{}{ACCENT}{c2}{RESET}  {MUTED}{d2}{RESET}\n",
                    " ".repeat(pad)
                )
            } else {
                format!("  {c1}  {d1}{}{c2}  {d2}\n", " ".repeat(pad))
            }
        };
        out.push_str(&pair(
            "abyss -doctor ",
            "health check",
            "abyss -tools  ",
            "tools available",
        ));
        out.push_str(&pair(
            "abyss -storage",
            "disk per project",
            "abyss -sandbox",
            "sandbox status",
        ));
        out.push_str(&pair(
            "abyss -version",
            "version & update",
            "abyss -host   ",
            "JSON for GUIs",
        ));
    } else {
        out.push_str(&help_row(
            "abyss -doctor",
            "",
            "health check",
            "-v for all",
            col_w,
            rich,
        ));
        out.push_str(&help_row(
            "abyss -tools",
            "",
            "tools available",
            "<name>",
            col_w,
            rich,
        ));
        out.push_str(&help_row(
            "abyss -storage",
            "",
            "disk per project",
            "prune",
            col_w,
            rich,
        ));
        out.push_str(&help_row(
            "abyss -sandbox",
            "",
            "sandbox status",
            "",
            col_w,
            rich,
        ));
        out.push_str(&help_row(
            "abyss -version",
            "",
            "version & update",
            "--check-update",
            col_w,
            rich,
        ));
        out.push_str(&help_row(
            "abyss -host",
            "",
            "JSON for GUIs",
            "",
            col_w,
            rich,
        ));
    }

    out.push_str(&cli_ui::section("More", width, rich));
    out.push('\n');
    out.push_str(&help_row(
        "abyss -<cmd> -h",
        "",
        "sub-commands & examples",
        "e.g. abyss -provider -h",
        col_w,
        rich,
    ));
    out.push_str(&help_row(
        "abyss -h all",
        "",
        "everything on one page",
        "",
        col_w,
        rich,
    ));
    out.push('\n');
    if rich {
        out.push_str(&format!(
            "  {FAINT}Global{RESET}  {MUTED}-project <dir>  -read-only  --json  --no-color  -db <path>  -script <file>{RESET}\n"
        ));
        out.push_str(&format!(
            "  {FAINT}Keys  {RESET}  {MUTED}ctrl+o panel · ctrl+g settings · ctrl+t plan · tab mode · ctrl+c quit · /help{RESET}\n\n"
        ));
    } else {
        out.push_str("  Global  -project <dir>  -read-only  --json  --no-color  -db <path>  -script <file>\n");
        out.push_str("  Keys    ctrl+o panel · ctrl+g settings · ctrl+t plan · tab mode · ctrl+c quit · /help\n");
    }
    out
}

fn render_help_all_rich(width: usize) -> String {
    let mut out = String::new();
    let ver = abyssalengine::DISPLAY_VERSION;
    out.push_str(&cli_ui::header(
        "abyss",
        Some(&format!("{ver} · full command reference")),
        width,
        true,
    ));
    let col_w = 38usize.min(width.saturating_sub(30).max(24));

    out.push_str(&cli_ui::section("Usage", width, true));
    out.push('\n');
    out.push_str(&help_row(
        "abyss",
        "[dir]",
        "open the workspace here (or in dir)",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -p",
        "\"fix the login bug\"",
        "run one prompt and exit",
        "",
        col_w,
        true,
    ));

    out.push_str(&cli_ui::section("Sessions", width, true));
    out.push('\n');
    out.push_str(&help_row(
        "abyss -session",
        "[list]",
        "interactive picker (or list in pipe)",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -resume",
        "<id> [-branch <id>]",
        "resume a session (and optional branch)",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -session rename",
        "<id> <title>",
        "rename a session",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -session remove",
        "<id>",
        "permanently delete a session (alias: delete, rm)",
        "",
        col_w,
        true,
    ));

    out.push_str(&cli_ui::section("Provider & Model", width, true));
    out.push('\n');
    out.push_str(&help_row(
        "abyss -provider list",
        "",
        "list connections (models, search, fetch) and presets",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -provider add",
        "<name> -key <k>",
        "add and verify [-preset|-base|-model]",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -provider key add",
        "<n> <k>",
        "add an API key (alias: key <n> <k>)",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -provider key list",
        "<n>",
        "list that provider's keys, masked (alias: keys)",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -provider key rm",
        "<n> <pos>",
        "remove key number <pos> (alias: dropkey)",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -provider default",
        "<name>",
        "set active default provider",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -provider remove",
        "<name>",
        "remove configuration (alias: rm, delete)",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -provider test",
        "<name>",
        "send a test request to verify it works",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -provider models",
        "<name>",
        "query provider for available models",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -provider dryrun",
        "<name> [m]",
        "show request payload without sending",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -provider timeout",
        "<n> <secs>",
        "call timeout in seconds (`default` to clear)",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -provider new-store",
        "--yes",
        "set unreadable key store aside, start anew",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -model",
        "[list [filter]]",
        "interactive model picker (or filtered list)",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -model set",
        "<id>",
        "set active model for workspace",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -settings",
        "",
        "what is in force for this workspace",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -set",
        "<key>=<value>",
        "workspace preference: temperature, top_p, thinking…",
        "",
        col_w,
        true,
    ));

    out.push_str(&cli_ui::section("Capabilities", width, true));
    out.push('\n');
    out.push_str(&help_row(
        "abyss -skills",
        "<op> [args]",
        "list, show, install, update, reload",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row("abyss -mcp", "<op> [args]", "list, status, add, import, approve, remove, enable, disable, validate, connect, test, disconnect, login, login-status, prompts, prompt, token, secret, reload", "", col_w, true));
    out.push_str(&format!(
        "  {FAINT}Add --scope user|project|private-project to configuration changes; --json for raw JSON.{RESET}\n"
    ));

    out.push_str(&cli_ui::section("Storage & Sandbox", width, true));
    out.push('\n');
    out.push_str(&help_row(
        "abyss -storage",
        "[list]",
        "every project folder: size, sessions, status, path",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -storage prune",
        "[--dry-run] [--yes]",
        "remove data for projects that are gone",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -sandbox",
        "[list]",
        "kernel status (Linux/macOS) or Windows entries",
        "",
        col_w,
        true,
    ));
    if abyssalengine::platform::OS == abyssalengine::platform::Os::Windows {
        out.push_str(&help_row(
            "abyss -sandbox reset",
            "",
            "take every Windows sandbox entry back",
            "",
            col_w,
            true,
        ));
        out.push_str(&help_row(
            "abyss -sandbox setup",
            "",
            "set up Abyssal's own sandbox account",
            "",
            col_w,
            true,
        ));
    } else {
        out.push_str(&help_row(
            "abyss -sandbox",
            "reset | setup",
            "Windows only (kernel confinement here)",
            "",
            col_w,
            true,
        ));
    }

    out.push_str(&cli_ui::section("Tools, Config & Diagnostics", width, true));
    out.push('\n');
    out.push_str(&help_row(
        "abyss -tools",
        "[<name>]",
        "list available tools (or full text of one)",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -config",
        "[show|check|defaults]",
        "inspect or validate global abyssal.toml",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -config set",
        "<key> <value>",
        "edit one global setting (vs -set for workspace)",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -config reset",
        "<key>",
        "restore default or inheritance",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -config explain",
        "<key>",
        "explain an effective dotted key",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -config format",
        "",
        "expand grouped settings without losing values",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -doctor",
        "[-v]",
        "health check; non-zero exit if failed (-v for all)",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -migrate",
        "[--check|--dry-run|--yes]",
        "copy legacy Rune data into Abyssal without modifying it",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -host",
        "",
        "line-delimited JSON, for a GUI frontend",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -version",
        "[--check-update]",
        "version, platform, commit (and remote update check)",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "abyss -help",
        "[all]",
        "compact help, -<cmd> -h, or this full reference",
        "",
        col_w,
        true,
    ));

    out.push_str(&cli_ui::section("Global Flags (Anywhere)", width, true));
    out.push('\n');
    out.push_str(&help_row(
        "-project",
        "<dir>",
        "act on this workspace",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "-db",
        "<path>",
        "use another engine database",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "-read-only",
        "",
        "offer no tool that can change anything",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "--no-color",
        "",
        "print without colour (or set NO_COLOR)",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "--json",
        "",
        "print raw JSON for inspection commands",
        "",
        col_w,
        true,
    ));
    out.push_str(&help_row(
        "-script",
        "<file>",
        "replay a recorded model script",
        "",
        col_w,
        true,
    ));

    out.push_str(&cli_ui::section("Keys (Interactive)", width, true));
    out.push('\n');
    out.push_str(&format!(
        "  {CODE}ctrl+o{RESET} {MUTED}session panel{RESET}   {CODE}ctrl+r{RESET} {MUTED}expand all{RESET}   {CODE}tab{RESET} {MUTED}permission mode{RESET}\n"
    ));
    out.push_str(&format!(
        "  {CODE}ctrl+g{RESET} {MUTED}settings{RESET}        {CODE}ctrl+t{RESET} {MUTED}plan{RESET}         {CODE}/undo{RESET} {MUTED}undo history{RESET}\n"
    ));
    out.push_str(&format!(
        "  {CODE}ctrl+c{RESET} {MUTED}stop / quit{RESET}     {CODE}esc{RESET} {MUTED}close{RESET}        {CODE}/help{RESET} {MUTED}commands{RESET}\n\n"
    ));
    out
}

fn render_help_topic(topic: &str, width: usize, rich: bool) -> Option<String> {
    let mut out = String::new();
    let w = 28usize;
    let danger_row = |cmd: &str, args: &str, desc: &str, extra: &str| {
        let left_plain_w = ansi::width(cmd)
            + if args.is_empty() {
                0
            } else {
                1 + ansi::width(args)
            };
        let pad = w.saturating_sub(left_plain_w).max(2);
        let tail = if extra.is_empty() {
            String::new()
        } else if rich {
            format!("  {FAINT}{extra}{RESET}")
        } else {
            format!("  {extra}")
        };
        if rich {
            let left = if args.is_empty() {
                format!("{REMOVED}{cmd}{RESET}")
            } else {
                format!("{REMOVED}{cmd}{RESET} {CODE}{args}{RESET}")
            };
            format!("  {left}{}{MUTED}{desc}{RESET}{tail}\n", " ".repeat(pad))
        } else if args.is_empty() {
            format!("  {cmd}{}{desc}{tail}\n", " ".repeat(pad))
        } else {
            format!("  {cmd} {args}{}{desc}{tail}\n", " ".repeat(pad))
        }
    };
    let head = |out: &mut String, cmd: &str, desc: &str, usage: &[&str]| {
        out.push_str(&cli_ui::header(cmd, Some(desc), width, rich));
        for (i, u) in usage.iter().enumerate() {
            let label = if i == 0 { "Usage" } else { "" };
            out.push_str(&format!("{}\n", cli_ui::kv(label, u, 7, rich)));
        }
    };
    let examples = |out: &mut String, lines: &[&str]| {
        out.push('\n');
        for (i, ex) in lines.iter().enumerate() {
            let label = if i == 0 { "Try" } else { "" };
            if rich {
                let pad = " ".repeat(7usize.saturating_sub(label.len()));
                out.push_str(&format!(
                    "  {FAINT}{label}{pad}{RESET}  {CODE}{ex}{RESET}\n"
                ));
            } else {
                let pad = " ".repeat(7usize.saturating_sub(label.len()));
                out.push_str(&format!("  {label}{pad}  {ex}\n"));
            }
        }
        out.push('\n');
    };

    match topic {
        "provider" => {
            head(
                &mut out,
                "abyss -provider",
                "connections to model, search and fetch services",
                &[
                    "abyss -provider [list] [--json]",
                    "abyss -provider <sub> <name> [options]",
                ],
            );
            out.push_str(&cli_ui::section("Look", width, rich));
            out.push('\n');
            out.push_str(&help_row(
                "list",
                "",
                "connections, status and presets",
                "--json",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "models",
                "<name>",
                "models this provider offers",
                "",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "test",
                "<name>",
                "send a test request",
                "[-model <m>]",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "dryrun",
                "<name> [model]",
                "show request payload, send nothing",
                "--json",
                w,
                rich,
            ));
            out.push_str(&cli_ui::section("Change", width, rich));
            out.push('\n');
            out.push_str(&help_row(
                "add",
                "<name> -key <k>",
                "add and verify",
                "[-preset|-base|-model]",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "default",
                "<name>",
                "make it the active provider",
                "",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "timeout",
                "<name> <secs>",
                "call timeout (`default` to clear)",
                "",
                w,
                rich,
            ));
            out.push_str(&cli_ui::section("Keys", width, rich));
            out.push('\n');
            out.push_str(&help_row(
                "key add",
                "<name> <key>",
                "add a key to the ring",
                "alias: key",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "key list",
                "<name>",
                "list keys, masked",
                "alias: keys",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "key rm",
                "<name> <n>",
                "remove key number n",
                "alias: dropkey",
                w,
                rich,
            ));
            out.push_str(&cli_ui::section_danger("Danger", width, rich));
            out.push('\n');
            out.push_str(&danger_row(
                "remove",
                "<name>",
                "delete the configuration",
                "alias: rm, delete",
            ));
            out.push_str(&danger_row(
                "new-store",
                "--yes",
                "set unreadable key store aside, start anew",
                "",
            ));
            examples(
                &mut out,
                &[
                    "abyss -provider add openrouter -key sk-or-…",
                    "abyss -provider test openrouter",
                ],
            );
        }
        "skills" => {
            head(
                &mut out,
                "abyss -skills",
                "skills for this workspace",
                &["abyss -skills <sub> [id] [--scope s] [--json]"],
            );
            out.push_str(&cli_ui::section("Look", width, rich));
            out.push('\n');
            out.push_str(&help_row(
                "list",
                "",
                "skills and their status",
                "--json",
                w,
                rich,
            ));
            out.push_str(&help_row("show", "<id>", "one skill in full", "", w, rich));
            out.push_str(&cli_ui::section("Change", width, rich));
            out.push('\n');
            out.push_str(&help_row(
                "install",
                "<source>",
                "add a skill folder or zip",
                "",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "update",
                "<source>",
                "refresh an installed skill",
                "",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "reload",
                "",
                "re-read skills from disk",
                "",
                w,
                rich,
            ));
            out.push_str(&format!(
                "\n{}\n\n",
                cli_ui::hint("Scope: --scope user|project (default: project)", rich)
            ));
        }
        "mcp" => {
            head(
                &mut out,
                "abyss -mcp",
                "MCP servers",
                &[
                    "abyss -mcp <sub> [name] [--scope s] [--json]",
                    "abyss -mcp add <name> -- <cmd> [args…]",
                ],
            );
            out.push_str(&cli_ui::section("Look", width, rich));
            out.push('\n');
            out.push_str(&help_row(
                "list",
                "",
                "servers and state",
                "alias: status",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "validate",
                "",
                "check the configuration",
                "",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "prompts | prompt",
                "<name>",
                "inspect or invoke MCP prompts",
                "",
                w,
                rich,
            ));
            out.push_str(&cli_ui::section("Change", width, rich));
            out.push('\n');
            out.push_str(&help_row(
                "add",
                "<name> <url|cmd>",
                "register a server",
                "",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "import",
                "<file>",
                "import mcpServers JSON",
                "",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "approve",
                "<name>",
                "approve a project server",
                "",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "enable | disable",
                "<name>",
                "toggle server in scope",
                "",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "reload",
                "",
                "reconnect enabled servers",
                "",
                w,
                rich,
            ));
            out.push_str(&cli_ui::section("Connect", width, rich));
            out.push('\n');
            out.push_str(&help_row(
                "connect | test",
                "<name>",
                "connect and probe tools",
                "",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "disconnect",
                "<name>",
                "close active connection",
                "",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "login | login-status",
                "<name>",
                "OAuth flow and status",
                "",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "token | secret",
                "<name>",
                "store credential from stdin",
                "",
                w,
                rich,
            ));
            out.push_str(&cli_ui::section_danger("Danger", width, rich));
            out.push('\n');
            out.push_str(&danger_row(
                "remove",
                "<name>",
                "remove server from selected scope",
                "",
            ));
            out.push_str(&format!(
                "\n{}\n\n",
                cli_ui::hint(
                    "Scope: --scope user|project|private-project (default: private-project)",
                    rich
                )
            ));
        }
        "session" => {
            head(
                &mut out,
                "abyss -session",
                "browse, rename or remove sessions",
                &[
                    "abyss -session [list] [--json]",
                    "abyss -session rename <id> <title>",
                    "abyss -session remove <id>",
                ],
            );
            out.push_str(&cli_ui::section("Actions", width, rich));
            out.push('\n');
            out.push_str(&help_row(
                "list",
                "",
                "picker in TTY, table in pipe",
                "--json",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "rename",
                "<id> <title>",
                "rename a session",
                "",
                w,
                rich,
            ));
            out.push_str(&cli_ui::section_danger("Danger", width, rich));
            out.push('\n');
            out.push_str(&danger_row(
                "remove",
                "<id>",
                "permanently delete session & scratch",
                "alias: delete, rm",
            ));
            examples(&mut out, &["abyss -session", "abyss -resume 42"]);
        }
        "resume" => {
            head(
                &mut out,
                "abyss -resume",
                "resume a session by id (and optional branch)",
                &["abyss -resume <id> [-branch <branch_id>]"],
            );
            examples(
                &mut out,
                &["abyss -resume 42", "abyss -resume 42 -branch b1"],
            );
        }
        "model" => {
            head(
                &mut out,
                "abyss -model",
                "pick or set the active model for this workspace",
                &[
                    "abyss -model [list [filter]] [--json]",
                    "abyss -model set <id>",
                ],
            );
            out.push_str(&cli_ui::section("Actions", width, rich));
            out.push('\n');
            out.push_str(&help_row(
                "list",
                "[filter]",
                "picker in TTY; filtered list in pipe",
                "--json",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "set",
                "<id>",
                "set active model for workspace",
                "",
                w,
                rich,
            ));
            examples(
                &mut out,
                &[
                    "abyss -model",
                    "abyss -model list flash",
                    "abyss -model set muse-ember-1.1:free",
                ],
            );
        }
        "settings" => {
            head(
                &mut out,
                "abyss -settings / -set",
                "workspace/session preferences (vs global -config)",
                &["abyss -settings [--json]", "abyss -set <key>=<value>"],
            );
            examples(
                &mut out,
                &[
                    "abyss -settings",
                    "abyss -set temperature=0.2",
                    "abyss -set thinking=on",
                ],
            );
        }
        "config" => {
            head(
                &mut out,
                "abyss -config",
                "global abyssal.toml settings",
                &["abyss -config [show|check|defaults|format|explain <key>|set <key> <value>|reset <key>]"],
            );
            out.push_str(&cli_ui::section("Look", width, rich));
            out.push('\n');
            out.push_str(&help_row(
                "show",
                "",
                "effective abyssal.toml",
                "--json",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "check",
                "",
                "validate configuration file",
                "--json",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "defaults",
                "",
                "factory defaults template",
                "",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "explain",
                "<dotted.key>",
                "effective value and timing",
                "--json",
                w,
                rich,
            ));
            out.push_str(&cli_ui::section("Change", width, rich));
            out.push('\n');
            out.push_str(&help_row(
                "set",
                "<key> <value>",
                "edit one global setting",
                "",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "reset",
                "<key>",
                "restore default or inheritance",
                "",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "format",
                "",
                "reformat grouped tables cleanly",
                "",
                w,
                rich,
            ));
            examples(
                &mut out,
                &[
                    "abyss -config explain generation.temperature",
                    "abyss -config set ui.theme amber",
                ],
            );
        }
        "tools" => {
            head(
                &mut out,
                "abyss -tools",
                "tools offered to the agent",
                &["abyss -tools [<name>] [--json] [-read-only]"],
            );
            examples(
                &mut out,
                &[
                    "abyss -tools",
                    "abyss -tools inspect_file",
                    "abyss -tools -read-only",
                ],
            );
        }
        "storage" => {
            head(
                &mut out,
                "abyss -storage",
                "disk usage per project and pruning stale folders",
                &[
                    "abyss -storage [list] [--json]",
                    "abyss -storage prune [--dry-run] [--yes]",
                ],
            );
            out.push_str(&cli_ui::section("Actions", width, rich));
            out.push('\n');
            out.push_str(&help_row(
                "list",
                "",
                "show size, sessions, status and path",
                "--json",
                w,
                rich,
            ));
            out.push_str(&cli_ui::section_danger("Danger", width, rich));
            out.push('\n');
            out.push_str(&danger_row(
                "prune",
                "[--dry-run] [--yes]",
                "remove folders for missing projects",
                "",
            ));
            examples(
                &mut out,
                &["abyss -storage", "abyss -storage prune --dry-run"],
            );
        }
        "sandbox" => {
            head(
                &mut out,
                "abyss -sandbox",
                "kernel confinement status or Windows access entries",
                &if abyssalengine::platform::OS == abyssalengine::platform::Os::Windows {
                    vec!["abyss -sandbox [list|reset|setup] [--json]"]
                } else {
                    vec!["abyss -sandbox [list] [--json]  (setup/reset are Windows only)"]
                },
            );
            examples(&mut out, &["abyss -sandbox", "abyss -sandbox --json"]);
        }
        "doctor" => {
            head(
                &mut out,
                "abyss -doctor",
                "check workspace, sandbox, providers and web services",
                &["abyss -doctor [-v] [--json]"],
            );
            out.push_str(&format!(
                "\n{}\n\n",
                cli_ui::hint(
                    "Exits non-zero if any check fails (×). Conditional warnings (!) keep exit 0.",
                    rich
                )
            ));
            examples(&mut out, &["abyss -doctor", "abyss -doctor -v"]);
        }
        "migrate" => {
            head(
                &mut out,
                "abyss -migrate",
                "copy or safely sync verified legacy Rune data (~/.rune) into Abyssal without modifying it",
                &[
                    "abyss -migrate [--from <path>] [--check] [--sync] [--replace-newer] [--sessions <ids>] [--dry-run] [--yes] [--reset] [--discard] [--json]",
                ],
            );
            out.push_str(&cli_ui::section("Options", width, rich));
            out.push('\n');
            out.push_str(&help_row(
                "--check",
                "",
                "inspect legacy source, active locks, and session diff without writing",
                "--json",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "--sync",
                "",
                "non-destructively merge missing or newer sessions into an initialized Abyssal home",
                "--replace-newer",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "--replace-newer",
                "",
                "with --sync --yes, allow updating matching sessions that are newer in legacy storage",
                "",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "--sessions <ids>",
                "",
                "with --sync, limit sync to comma-separated session ids (e.g. 956,987)",
                "",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "--dry-run",
                "",
                "preview what would be copied or synced without writing",
                "--json",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "--yes",
                "",
                "copy or sync non-destructively without interactive prompt",
                "--json",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "--from <path>",
                "",
                "specify a custom legacy Rune directory instead of ~/.rune",
                "",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "--reset",
                "",
                "discard any paused staging copy and start migration from scratch",
                "",
                w,
                rich,
            ));
            out.push_str(&help_row(
                "--discard",
                "",
                "delete any paused staging copy without starting migration",
                "",
                w,
                rich,
            ));
            out.push_str(&format!(
                "\n{}\n\n",
                cli_ui::hint(
                    "Your original ~/.rune folder is opened read-only and never modified or deleted.",
                    rich
                )
            ));
            examples(
                &mut out,
                &[
                    "abyss -migrate --check",
                    "abyss -migrate --dry-run",
                    "abyss -migrate",
                ],
            );
        }
        "p" => {
            head(
                &mut out,
                "abyss -p",
                "run one prompt without opening the full-screen UI",
                &["abyss -p \"<prompt>\" [-project <dir>] [--no-color]"],
            );
            examples(
                &mut out,
                &[
                    "abyss -p \"explain Cargo.toml\"",
                    "echo | abyss -p \"summarize this\"",
                ],
            );
        }
        "version" => {
            head(
                &mut out,
                "abyss -version",
                "show version, build target and git commit",
                &["abyss -version [--check-update] [--json]"],
            );
            examples(
                &mut out,
                &["abyss -version", "abyss -version --check-update"],
            );
        }
        "host" => {
            head(
                &mut out,
                "abyss -host",
                "line-delimited JSON engine host for GUI frontends",
                &["abyss -host [-project <dir>] [-db <path>] [-read-only]"],
            );
            out.push('\n');
        }
        _ => return None,
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

pub fn tools(out: &Value, single: Option<&str>, force_json: bool) -> bool {
    let items = out["tools"].as_array().map(|v| v.as_slice()).unwrap_or(&[]);
    if let Some(name) = single {
        let found = items.iter().find(|t| t["name"].as_str() == Some(name));
        let Some(tool) = found else {
            let names: Vec<&str> = items.iter().filter_map(|t| t["name"].as_str()).collect();
            let dym = cli_ui::suggest(name, &names, 3);
            let err_rich = std::io::IsTerminal::is_terminal(&std::io::stderr())
                && ansi::depth() != ansi::Depth::None;
            eprint!(
                "{}",
                cli_ui::error_block(
                    "unknown tool",
                    name,
                    &dym,
                    None,
                    None,
                    None,
                    Some("abyss -tools"),
                    err_rich,
                )
            );
            return false;
        };
        if force_json {
            print_json(tool);
            return true;
        }
        let rich = cli_ui::is_rich();
        let width = cli_ui::cols();
        let writes = tool["mutates"].as_bool().unwrap_or(false);
        let badge = if writes { Badge::Warn } else { Badge::Info };
        let kind = if writes {
            "changes workspace"
        } else {
            "read-only"
        };
        print!(
            "{}",
            cli_ui::header(
                name,
                Some(&format!("{} {kind}", badge.glyph())),
                width,
                rich
            )
        );
        let desc = tool["description"].as_str().unwrap_or("(no description)");
        if rich {
            for line in markdown::render(desc.trim(), cli_ui::inner_width(width)) {
                println!("  {line}");
            }
        } else {
            println!("{desc}");
        }
        println!();
        return true;
    }

    if force_json {
        print_json(out);
        return true;
    }

    let rich = cli_ui::is_rich();
    if !rich {
        let name_w = items
            .iter()
            .map(|t| t["name"].as_str().unwrap_or("?").len())
            .max()
            .unwrap_or(12);
        for tool in items {
            let name = tool["name"].as_str().unwrap_or("?");
            let writes = tool["mutates"].as_bool().unwrap_or(false);
            let first = tool["description"]
                .as_str()
                .unwrap_or("")
                .lines()
                .next()
                .unwrap_or("");
            println!(
                "{name:<name_w$}  {}  {first}",
                if writes { "changes" } else { "reads  " }
            );
        }
        return true;
    }

    let width = cli_ui::cols();
    let reads = items
        .iter()
        .filter(|t| !t["mutates"].as_bool().unwrap_or(false))
        .count();
    let writes = items.len().saturating_sub(reads);
    let legend = format!(
        "{} {FAINT}read-only{RESET}  {} {FAINT}changes things{RESET}",
        Badge::Info.styled(true),
        Badge::Warn.styled(true)
    );
    print!(
        "{}",
        cli_ui::header_with_right(
            "Tools",
            Some(&format!(
                "{} · {reads} read-only · {writes} mutating",
                items.len()
            )),
            Some(&legend),
            width,
            true
        )
    );
    let rows: Vec<Vec<String>> = items
        .iter()
        .map(|t| {
            let writes = t["mutates"].as_bool().unwrap_or(false);
            let badge = if writes { Badge::Warn } else { Badge::Info };
            let name = t["name"].as_str().unwrap_or("?");
            let first = t["description"]
                .as_str()
                .unwrap_or("")
                .lines()
                .next()
                .unwrap_or("");
            vec![format!("{} {name}", badge.styled(true)), dim(first)]
        })
        .collect();
    print!(
        "{}",
        cli_ui::table_flex(
            &[
                TableCol::fixed("Tool", false),
                TableCol::wrap("Description")
            ],
            &rows,
            width,
            true
        )
    );
    println!(
        "\n{}\n",
        cli_ui::hint("Full text: abyss -tools <name>  ·  Raw JSON: --json", true)
    );
    true
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

fn format_session_branch_info(s: &Value) -> String {
    let branches = s["branches"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let active_branch = s["active_branch"]
        .as_str()
        .filter(|b| !b.is_empty())
        .or_else(|| {
            branches
                .iter()
                .find(|b| b["active"].as_bool() == Some(true))
                .and_then(|b| b["branch_id"].as_str())
        })
        .unwrap_or("main");
    let branch_count = s["branch_count"]
        .as_u64()
        .or_else(|| (!branches.is_empty()).then_some(branches.len() as u64))
        .unwrap_or(1)
        .max(1);
    if branch_count > 1 {
        format!("{active_branch} +{}", branch_count - 1)
    } else {
        active_branch.to_string()
    }
}

pub fn session(
    d: &mut Driver,
    what: Session,
    project: Option<std::path::PathBuf>,
    force_json: bool,
) -> Result<(), String> {
    let rich = cli_ui::is_rich();
    let width = cli_ui::cols();
    match what {
        Session::List => {
            let here = crate::driver::workspace(project).ok();
            let out = d.call(|id| Command::SessionList {
                id,
                project: here.clone(),
            })?;
            let legacy_sessions = abyssalengine::store::identity::legacy_rune_home()
                .map(|lh| abyssalengine::store::identity::list_legacy_sessions(&lh))
                .unwrap_or_default();
            if force_json {
                let mut v = out.clone();
                if !legacy_sessions.is_empty() {
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert(
                            "legacy_rune_sessions".into(),
                            serde_json::json!(legacy_sessions),
                        );
                    }
                }
                print_json(&v);
                return Ok(());
            }
            let list = out["sessions"].as_array().cloned().unwrap_or_default();
            if list.is_empty() {
                if rich {
                    println!(
                        "{}",
                        cli_ui::empty_state(
                            "No sessions yet.",
                            "Run `abyss` to start a new session.",
                            true
                        )
                    );
                } else {
                    println!("No sessions yet.");
                }
                if !legacy_sessions.is_empty() {
                    println!(
                        "{}",
                        cli_ui::hint(
                            &format!(
                                "{} legacy Rune session(s) found read-only in ~/.rune — run `abyss -migrate` to copy them into Abyssal.",
                                legacy_sessions.len()
                            ),
                            rich
                        )
                    );
                }
                return Ok(());
            }
            let first_proj = list[0]["project"].as_str().unwrap_or("");
            let single_project = list
                .iter()
                .all(|s| s["project"].as_str().unwrap_or("") == first_proj);
            let sub = if single_project && !first_proj.is_empty() {
                format!(
                    "{} · {}",
                    list.len(),
                    cli_ui::middle_truncate_path(first_proj, width.saturating_sub(24).max(20))
                )
            } else {
                format!("{}", list.len())
            };
            print!("{}", cli_ui::header("Sessions", Some(&sub), width, rich));

            let mut cols = vec![
                TableCol::fixed("ID", true),
                TableCol::fixed("Size", true),
                TableCol::id("Title"),
                TableCol::fixed("Branch", false),
            ];
            let proj_col = if crate::ui::term::is_tty() {
                TableCol::path("Project")
            } else {
                TableCol::fixed("Project", false)
            };
            if !single_project {
                cols.push(proj_col);
            }
            let rows: Vec<Vec<String>> = list
                .iter()
                .map(|s| {
                    let size_str = crate::ui::picker::format_session_size(
                        s["size_bytes"].as_u64().unwrap_or(0),
                    );
                    let mut r = vec![
                        s["id"].as_i64().unwrap_or(0).to_string(),
                        size_str,
                        s["title"].as_str().unwrap_or("(untitled)").to_string(),
                        dim(&format_session_branch_info(s)),
                    ];
                    if !single_project {
                        r.push(dim(s["project"].as_str().unwrap_or("")));
                    }
                    r
                })
                .collect();
            let rendered = if crate::ui::term::is_tty() {
                cli_ui::table_flex(&cols, &rows, width, rich)
            } else {
                cli_ui::table_flex_uncut(&cols, &rows, width, rich)
            };
            print!("{rendered}");
            println!(
                "\n{}\n",
                cli_ui::hint(
                    "rename <id> <title> · remove <id> · open: abyss -resume <id> · --json",
                    rich
                )
            );
            if !legacy_sessions.is_empty() {
                println!(
                    "{}\n",
                    cli_ui::hint(
                        &format!(
                            "{} legacy Rune session(s) found read-only in ~/.rune — run `abyss -migrate` to copy them into Abyssal.",
                            legacy_sessions.len()
                        ),
                        rich
                    )
                );
            }
        }
        Session::Rename { id: session, title } => {
            d.call(|id| Command::SessionRename {
                id,
                session,
                title: title.clone(),
            })?;
            println!(
                "{}",
                cli_ui::notice(
                    Badge::Ok,
                    &format!("Renamed session #{session} to {title:?}."),
                    rich
                )
            );
        }
        Session::Delete { id: session } => {
            d.call(|id| Command::SessionDelete { id, session })?;
            println!(
                "{}",
                cli_ui::notice(
                    Badge::Ok,
                    &format!("Removed session #{session}, its undo history, and its scratch."),
                    rich
                )
            );
        }
    }
    Ok(())
}

fn format_session_id_preview(
    entries: &[abyssalengine::store::identity::SessionDiffEntry],
) -> String {
    if entries.is_empty() {
        return "none".into();
    }
    let preview: Vec<String> = entries
        .iter()
        .take(5)
        .map(|e| {
            let mut tag = format!("#{}", e.id);
            if e.id_collision {
                tag.push_str(" (remap)");
            }
            if e.source_active {
                tag.push_str(" (active)");
            }
            tag
        })
        .collect();
    if entries.len() > 5 {
        format!(
            "{} ({} total: {}…)",
            entries.len(),
            entries.len(),
            preview.join(", ")
        )
    } else {
        format!("{} ({})", entries.len(), preview.join(", "))
    }
}

fn print_sync_report(
    rep: &abyssalengine::store::identity::SyncReport,
    force_json: bool,
) -> Result<(), String> {
    if force_json {
        print_json(&serde_json::to_value(rep).map_err(|e| e.to_string())?);
        return Ok(());
    }
    let rich = cli_ui::is_rich();
    let width = cli_ui::cols();
    print!(
        "{}",
        cli_ui::header(
            "abyss -migrate",
            Some(if rep.dry_run { "sync preview" } else { "sync" }),
            width,
            rich,
        )
    );
    let added = if rep.added_sessions.is_empty() {
        "none".into()
    } else {
        rep.added_sessions
            .iter()
            .map(|(s, d)| {
                if s == d {
                    format!("#{s}")
                } else {
                    format!("#{s}->#{d}")
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let updated = if rep.updated_sessions.is_empty() {
        "none".into()
    } else {
        rep.updated_sessions
            .iter()
            .map(|id| format!("#{id}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    println!("{}", cli_ui::kv("Added", &added, 22, rich));
    println!("{}", cli_ui::kv("Updated (newer)", &updated, 22, rich));
    println!(
        "{}",
        cli_ui::kv(
            "Preserved in Abyssal",
            &rep.preserved_in_destination.to_string(),
            22,
            rich
        )
    );
    if !rep.skipped_newer_in_dest.is_empty() {
        let s = rep
            .skipped_newer_in_dest
            .iter()
            .map(|id| format!("#{id}"))
            .collect::<Vec<_>>()
            .join(", ");
        println!("{}", cli_ui::kv("Kept (newer here)", &s, 22, rich));
    }
    if !rep.skipped_newer_in_source_unconfirmed.is_empty() {
        let s = rep
            .skipped_newer_in_source_unconfirmed
            .iter()
            .map(|id| format!("#{id}"))
            .collect::<Vec<_>>()
            .join(", ");
        println!("{}", cli_ui::kv("Skipped (confirm)", &s, 22, rich));
    }
    if !rep.skipped_locked.is_empty() {
        let s = rep
            .skipped_locked
            .iter()
            .map(|id| format!("#{id}"))
            .collect::<Vec<_>>()
            .join(", ");
        println!("{}", cli_ui::kv("Skipped (active)", &s, 22, rich));
    }
    if let Some(bk) = &rep.backup_dir {
        println!(
            "{}",
            cli_ui::kv("Backup", &bk.display().to_string(), 22, rich)
        );
    }
    if !rep.dry_run {
        println!(
            "{}",
            cli_ui::kv(
                "Files / objects",
                &format!("{} / {}", rep.files_copied, rep.objects_copied),
                22,
                rich,
            )
        );
    }
    let msg = if rep.dry_run {
        "Dry run complete. Nothing was written or modified."
    } else if !rep.skipped_newer_in_source_unconfirmed.is_empty()
        && rep.added_sessions.is_empty()
        && rep.updated_sessions.is_empty()
    {
        "No sessions updated yet. Re-run with `--replace-newer` (or interactively) to update newer legacy sessions."
    } else if rep.added_sessions.is_empty() && rep.updated_sessions.is_empty() {
        "Already in sync. Original Rune data stayed untouched."
    } else {
        "Sync complete. Original Rune data stayed untouched and Abyssal-only sessions were preserved."
    };
    println!("\n{}", cli_ui::notice(Badge::Ok, msg, rich));
    Ok(())
}

fn confirm_sync_prompt(diff: &abyssalengine::store::identity::MigrationDiff) -> bool {
    use std::io::Write;
    let rich = cli_ui::is_rich();
    let width = cli_ui::cols();
    print!(
        "{}",
        cli_ui::header("abyss -migrate", Some("sync"), width, rich)
    );
    println!(
        "{}",
        cli_ui::kv(
            "New in Rune",
            &format_session_id_preview(&diff.only_in_source),
            22,
            rich
        )
    );
    println!(
        "{}",
        cli_ui::kv(
            "Newer in Rune",
            &format_session_id_preview(&diff.newer_in_source),
            22,
            rich
        )
    );
    println!(
        "{}",
        cli_ui::kv(
            "Preserved in Abyssal",
            &diff.only_in_destination.len().to_string(),
            22,
            rich
        )
    );
    if !diff.newer_in_destination.is_empty() {
        println!(
            "{}",
            cli_ui::kv(
                "Kept (newer here)",
                &diff.newer_in_destination.len().to_string(),
                22,
                rich
            )
        );
    }
    if diff.source_locks.is_busy() {
        println!(
            "\n{}",
            cli_ui::notice(
                Badge::Warn,
                &format!(
                    "Legacy Rune is active ({}); active sessions will be skipped safely.",
                    diff.source_locks.summary()
                ),
                rich,
            )
        );
    }
    println!();
    println!("  [1] Sync safely  (creates a backup before updating)");
    println!("  [2] Exit  (change nothing)");
    eprint!("\n  Choice [1/2] (default 2): ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_ascii_lowercase().as_str(), "1" | "y" | "yes")
}

#[allow(clippy::too_many_arguments)]
pub fn migrate(
    from: Option<std::path::PathBuf>,
    check: bool,
    sync: bool,
    replace_newer: bool,
    sessions: Option<Vec<i64>>,
    dry_run: bool,
    yes: bool,
    reset: bool,
    discard: bool,
    force_json: bool,
) -> Result<bool, String> {
    use abyssalengine::store::identity;
    let dst = abyssalengine::store::Db::home_dir().map_err(|e| e.to_string())?;
    if discard {
        let had = identity::inspect_staging(&dst, None).is_some();
        identity::discard_staging(&dst).map_err(|e| e.to_string())?;
        if force_json {
            print_json(&serde_json::json!({ "discarded": had, "destination": dst }));
        } else {
            let msg = if had {
                "Paused migration discarded. Original Rune data stayed untouched."
            } else {
                "No paused migration found."
            };
            println!("{}", cli_ui::notice(Badge::Ok, msg, cli_ui::is_rich()));
        }
        return Ok(true);
    }
    let src = from
        .or_else(identity::legacy_rune_home)
        .ok_or_else(|| "could not determine legacy Rune home directory".to_string())?;
    let info = identity::check_migration(&src, &dst);

    if check {
        if force_json {
            print_json(&serde_json::to_value(&info).map_err(|e| e.to_string())?);
        } else {
            let rich = cli_ui::is_rich();
            let width = cli_ui::cols();
            print!(
                "{}",
                cli_ui::header("abyss -migrate", Some("check"), width, rich)
            );
            println!(
                "{}",
                cli_ui::kv(
                    "Legacy source",
                    &info.source.display().to_string(),
                    20,
                    rich
                )
            );
            println!(
                "{}",
                cli_ui::kv(
                    "Abyssal destination",
                    &info.destination.display().to_string(),
                    20,
                    rich
                )
            );
            println!("{}", cli_ui::section("Status", width, rich));
            let flag_badge = |b: bool| if b { Badge::Ok } else { Badge::Inactive };
            println!(
                "{}",
                cli_ui::status_row(
                    flag_badge(info.legacy_valid),
                    "Valid Rune home",
                    if info.legacy_valid { "yes" } else { "no" },
                    22,
                    rich
                )
            );
            println!(
                "{}",
                cli_ui::status_row(
                    if info.session_count > 0 {
                        Badge::Ok
                    } else {
                        Badge::Inactive
                    },
                    "Sessions found",
                    &info.session_count.to_string(),
                    22,
                    rich
                )
            );
            println!(
                "{}",
                cli_ui::status_row(
                    flag_badge(info.has_config),
                    "Config (rune.toml)",
                    if info.has_config { "present" } else { "none" },
                    22,
                    rich
                )
            );
            println!(
                "{}",
                cli_ui::status_row(
                    flag_badge(info.has_vault),
                    "Encrypted vault + key",
                    if info.has_vault { "present" } else { "none" },
                    22,
                    rich
                )
            );
            println!(
                "{}",
                cli_ui::status_row(
                    flag_badge(info.has_browser_profiles),
                    "Browser profiles",
                    if info.has_browser_profiles {
                        "present"
                    } else {
                        "none"
                    },
                    22,
                    rich
                )
            );
            println!(
                "{}",
                cli_ui::status_row(
                    if info.destination_initialized {
                        Badge::Warn
                    } else {
                        Badge::Ok
                    },
                    "Destination data",
                    if info.destination_initialized {
                        "already initialized"
                    } else if info.destination_empty_skeleton {
                        "empty skeleton (safe to migrate)"
                    } else {
                        "empty"
                    },
                    22,
                    rich
                )
            );
            if let Some(locks) = &info.source_locks {
                println!(
                    "{}",
                    cli_ui::status_row(
                        if locks.is_busy() {
                            Badge::Warn
                        } else {
                            Badge::Ok
                        },
                        "Source locks",
                        &if locks.is_busy() {
                            format!("active ({})", locks.summary())
                        } else {
                            "idle".into()
                        },
                        22,
                        rich
                    )
                );
            }
            if let Some(locks) = &info.destination_locks {
                println!(
                    "{}",
                    cli_ui::status_row(
                        if locks.is_busy() {
                            Badge::Warn
                        } else {
                            Badge::Ok
                        },
                        "Destination locks",
                        &if locks.is_busy() {
                            format!("active ({})", locks.summary())
                        } else {
                            "idle".into()
                        },
                        22,
                        rich
                    )
                );
            }
            if info.destination_foreign {
                println!(
                    "{}",
                    cli_ui::status_row(
                        Badge::Fail,
                        "Foreign folder",
                        "refusing to overwrite",
                        22,
                        rich
                    )
                );
            }
            if let Some(st) = &info.incomplete_migration {
                println!(
                    "{}",
                    cli_ui::status_row(
                        Badge::Warn,
                        "Paused migration",
                        &format!(
                            "{}/{} files saved{}",
                            st.completed_files,
                            st.total_files,
                            if st.source_matches {
                                ""
                            } else {
                                " (different source)"
                            }
                        ),
                        22,
                        rich
                    )
                );
            }
            if info.dismissal_marked {
                println!(
                    "{}",
                    cli_ui::status_row(Badge::Info, "Startup prompt", "dismissed", 22, rich)
                );
            }
            if let Some(diff) = &info.diff {
                println!("{}", cli_ui::section("Sync status", width, rich));
                println!(
                    "{}",
                    cli_ui::kv("In sync", &diff.in_sync_count.to_string(), 22, rich)
                );
                println!(
                    "{}",
                    cli_ui::kv(
                        "Only in Rune",
                        &format_session_id_preview(&diff.only_in_source),
                        22,
                        rich
                    )
                );
                println!(
                    "{}",
                    cli_ui::kv(
                        "Newer in Rune",
                        &format_session_id_preview(&diff.newer_in_source),
                        22,
                        rich
                    )
                );
                println!(
                    "{}",
                    cli_ui::kv(
                        "Only in Abyssal",
                        &format_session_id_preview(&diff.only_in_destination),
                        22,
                        rich
                    )
                );
                println!(
                    "{}",
                    cli_ui::kv(
                        "Newer in Abyssal",
                        &format_session_id_preview(&diff.newer_in_destination),
                        22,
                        rich
                    )
                );
                if diff.has_source_changes() {
                    println!(
                        "\n{}",
                        cli_ui::hint(
                            "Run `abyss -migrate --sync` to merge safely (backup created automatically).",
                            rich,
                        )
                    );
                }
            }
            println!();
        }
        return Ok(true);
    }

    if !info.legacy_valid {
        return Err(format!(
            "`{}` does not contain a valid Atoryn Studio Rune data directory",
            src.display()
        ));
    }

    if sync || (info.destination_initialized && !yes && !dry_run && !force_json) {
        if !info.destination_initialized {
            return Err(format!(
                "destination `{}` is not initialized yet; run `abyss -migrate` first",
                dst.display()
            ));
        }
        let diff = info
            .diff
            .clone()
            .unwrap_or_else(|| identity::inspect_migration_diff(&src, &dst).unwrap_or_default());
        if !dry_run && !yes {
            if !diff.has_source_changes() {
                if diff.source_locks.is_busy() {
                    println!(
                        "{}",
                        cli_ui::notice(
                            Badge::Warn,
                            &format!(
                                "No newer sessions on disk, but legacy Rune is still active ({}). Close Rune to ensure all changes are flushed.",
                                diff.source_locks.summary()
                            ),
                            cli_ui::is_rich(),
                        )
                    );
                    return Ok(false);
                }
                println!(
                    "{}",
                    cli_ui::notice(
                        Badge::Ok,
                        &format!(
                            "Abyssal is already up to date with Rune ({} Abyssal-only session(s) preserved).",
                            diff.only_in_destination.len()
                        ),
                        cli_ui::is_rich(),
                    )
                );
                return Ok(true);
            }
            if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                return Err(
                    "sync requires confirmation; re-run interactively or pass `--sync --yes` (add `--replace-newer` to update newer legacy sessions)"
                        .into(),
                );
            }
            if !confirm_sync_prompt(&diff) {
                println!(
                    "{}",
                    cli_ui::notice(
                        Badge::Info,
                        "Sync cancelled. Nothing was modified.",
                        cli_ui::is_rich()
                    )
                );
                return Ok(true);
            }
        }
        let allow_replace = if !yes && !dry_run {
            true
        } else {
            replace_newer
        };
        let opts = identity::SyncOptions {
            dry_run,
            sessions,
            allow_replace_newer: allow_replace,
        };
        let rep = identity::sync_legacy_sessions(&src, &dst, &opts).map_err(|e| e.to_string())?;
        print_sync_report(&rep, force_json)?;
        return Ok(true);
    }

    if !dry_run && !yes {
        if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            return Err(
                "migration requires confirmation; re-run interactively or pass `--yes` (or `--dry-run` to preview)".into(),
            );
        }
        if reset {
            identity::discard_staging(&dst).map_err(|e| e.to_string())?;
        }
        let info = if reset {
            identity::check_migration(&src, &dst)
        } else {
            info
        };
        if let Some(locks) = &info.source_locks {
            if locks.is_busy() {
                return Err(format!(
                    "legacy Rune is still active ({}); close Rune and retry `abyss -migrate` (nothing was modified)",
                    locks.summary()
                ));
            }
        }
        match crate::ui::migrate_ui::run_interactive(&info, None, false, false) {
            (crate::ui::migrate_ui::MigrateOutcome::Migrated, Some(rep), _) => {
                if force_json {
                    print_json(&serde_json::to_value(&rep).map_err(|e| e.to_string())?);
                } else if !cli_ui::is_rich() {
                    println!(
                        "Migrated {} session(s) and {} file(s) from `{}` to `{}` (secrets_verified={}, browser_profiles_renamed={}). Original Rune data was left untouched.",
                        rep.sessions_migrated,
                        rep.files_copied,
                        rep.source.display(),
                        rep.destination.display(),
                        rep.secrets_verified,
                        rep.browser_profiles_renamed
                    );
                }
                return Ok(true);
            }
            (crate::ui::migrate_ui::MigrateOutcome::Paused, _, _) => {
                return Ok(true);
            }
            (crate::ui::migrate_ui::MigrateOutcome::Discarded, _, _) => {
                return Ok(true);
            }
            (crate::ui::migrate_ui::MigrateOutcome::Failed, _, _) => {
                // `run_interactive` already printed the real error cause cleanly.
                return Ok(false);
            }
            _ => {
                println!(
                    "{}",
                    cli_ui::notice(
                        Badge::Info,
                        "Migration cancelled. Nothing was copied.",
                        cli_ui::is_rich(),
                    )
                );
                return Ok(true);
            }
        }
    }

    let rep = match crate::ui::migrate_ui::run_with_progress(
        &src, &dst, None, dry_run, !reset, force_json,
    ) {
        Ok(rep) => rep,
        Err((_, true)) => return Ok(false),
        Err((msg, false)) => return Err(msg),
    };
    if force_json {
        print_json(&serde_json::to_value(&rep).map_err(|e| e.to_string())?);
    } else if !cli_ui::is_rich() {
        if rep.dry_run {
            println!(
                "Dry run: would copy {} session(s) from `{}` to `{}` (config={}, db={}, browser_profiles_renamed={}). Nothing written.",
                rep.sessions_migrated,
                rep.source.display(),
                rep.destination.display(),
                rep.config_migrated,
                rep.db_migrated,
                rep.browser_profiles_renamed
            );
        } else {
            println!(
                "Migrated {} session(s) and {} file(s) from `{}` to `{}` (secrets_verified={}, browser_profiles_renamed={}). Original Rune data was left untouched.",
                rep.sessions_migrated,
                rep.files_copied,
                rep.source.display(),
                rep.destination.display(),
                rep.secrets_verified,
                rep.browser_profiles_renamed
            );
        }
    }
    Ok(true)
}

// ---------------------------------------------------------------------------
// Sandbox
// ---------------------------------------------------------------------------

pub fn sandbox(what: SandboxCmd, force_json: bool) -> Result<(), String> {
    use abyssalengine::platform::{self, Os};
    let rich = cli_ui::is_rich();
    let width = cli_ui::cols();
    if let SandboxCmd::AccountSetup { ref path } = what {
        return platform::setup_sandbox_account(path);
    }
    let kernel = match platform::OS {
        Os::Linux => Some("Landlock"),
        Os::MacOs => Some("Seatbelt"),
        Os::Windows => None,
    };
    if let Some(kernel) = kernel {
        if force_json {
            print_json(&json!({
                "platform": kernel.to_ascii_lowercase(),
                "mode": "kernel",
                "disk_entries": 0,
            }));
            return Ok(());
        }
        print!("{}", cli_ui::header("Sandbox", Some(kernel), width, rich));
        println!(
            "{}",
            cli_ui::status_row(
                Badge::Ok,
                "kernel",
                &format!("{kernel} confines commands in the kernel"),
                10,
                rich
            )
        );
        let note = match what {
            SandboxCmd::List => "nothing to set up or take back on this system",
            SandboxCmd::Setup => "no dedicated account needed on this system (Windows only)",
            SandboxCmd::Reset | SandboxCmd::AccountSetup { .. } => {
                "no disk entries to take back on this system (Windows only)"
            }
        };
        println!(
            "{}",
            cli_ui::status_row(Badge::Info, "on disk", note, 10, rich)
        );
        println!(
            "\n{}\n",
            cli_ui::hint("Check confinement details: abyss -doctor", rich)
        );
        return Ok(());
    }

    let home = abyssalengine::store::Db::home_dir().map_err(|e| e.to_string())?;
    let ledger = abyssalengine::sandbox::grants_ledger(&home);
    let entries = |n: usize| if n == 1 { "entry" } else { "entries" };
    match what {
        SandboxCmd::AccountSetup { ref path } => platform::setup_sandbox_account(path),
        SandboxCmd::Setup => {
            platform::set_up_sandbox_account()?;
            let msg = "Abyssal's sandbox account is set up: confined commands run under it from their next session.";
            println!("{}", cli_ui::notice(Badge::Ok, msg, rich));
            Ok(())
        }
        SandboxCmd::List => {
            let recorded = platform::recorded_grants(&ledger)
                .map_err(|e| format!("{}: {e}", ledger.display()))?;
            if force_json {
                let items: Vec<Value> = recorded
                    .iter()
                    .map(|e| json!({"write": e.write, "path": e.path.display().to_string()}))
                    .collect();
                print_json(&json!({"platform": "windows", "entries": items}));
                return Ok(());
            }
            if recorded.is_empty() {
                print!(
                    "{}",
                    cli_ui::header("Sandbox", Some("Windows"), width, rich)
                );
                println!(
                    "{}",
                    cli_ui::empty_state(
                        "No access entry of Abyssal's sandbox is on disk.",
                        "",
                        rich
                    )
                );
                println!();
                return Ok(());
            }
            print!(
                "{}",
                cli_ui::header(
                    "Sandbox",
                    Some(&format!("{} {}", recorded.len(), entries(recorded.len()))),
                    width,
                    rich
                )
            );
            let rows: Vec<Vec<String>> = recorded
                .iter()
                .map(|e| {
                    let access = if e.write {
                        tint(WARN, "write")
                    } else {
                        dim("read")
                    };
                    vec![access, e.path.display().to_string()]
                })
                .collect();
            print!(
                "{}",
                cli_ui::table_flex(
                    &[TableCol::fixed("Access", false), TableCol::path("Path")],
                    &rows,
                    width,
                    rich
                )
            );
            println!(
                "\n{}\n",
                cli_ui::hint("Take every access entry back: abyss -sandbox reset", rich)
            );
            Ok(())
        }
        SandboxCmd::Reset => {
            let forgotten = platform::forget_grants(&ledger)
                .map_err(|e| format!("{}: {e}", ledger.display()))?;
            let taken = format!(
                "Took back {} access {}.",
                forgotten.removed,
                entries(forgotten.removed)
            );
            println!("{}", cli_ui::notice(Badge::Ok, &taken, rich));
            if forgotten.absent > 0 {
                let msg = format!(
                    "{} more {} gone already.",
                    forgotten.absent,
                    if forgotten.absent == 1 { "was" } else { "were" }
                );
                println!("{}", cli_ui::hint(&msg, rich));
            }
            for (entry, why) in &forgotten.kept {
                println!(
                    "{}",
                    cli_ui::status_row(
                        Badge::Warn,
                        "kept",
                        &format!("{}: {why}", entry.path.display()),
                        6,
                        rich
                    )
                );
            }
            if !forgotten.kept.is_empty() {
                println!(
                    "{}",
                    cli_ui::hint(
                        "What was kept stays recorded; run the reset again to retry.",
                        rich
                    )
                );
            }
            if let Err(err) = platform::remove_sandbox_account() {
                if rich {
                    eprintln!(
                        "{}",
                        cli_ui::notice(
                            Badge::Warn,
                            &format!("Sandbox account cleanup: {err}"),
                            true
                        )
                    );
                } else {
                    eprintln!("warning: sandbox account cleanup: {err}");
                }
            }
            println!(
                "{}",
                cli_ui::hint(
                    "An Abyssal process still running lets its commands in again at their next start.",
                    rich
                )
            );
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Storage
// ---------------------------------------------------------------------------

pub fn storage(d: &mut Driver, what: Storage, force_json: bool) -> Result<(), String> {
    use abyssalengine::proto::{StorageFolder, StoragePruned};
    let out = d.call(|id| Command::StorageList { id })?;
    let folders: Vec<StorageFolder> =
        serde_json::from_value(out["folders"].clone()).map_err(|e| e.to_string())?;
    let size = abyssalengine::media::human;
    let rich = cli_ui::is_rich();
    let width = cli_ui::cols();

    let render_table = |items: &[&StorageFolder], max_bytes: u64| {
        let show_bar = rich && width >= 80;
        let mut cols = vec![
            TableCol::fixed("Size", true),
            TableCol::fixed("Sess", true),
            TableCol::fixed("Status", false),
        ];
        if show_bar {
            cols.push(TableCol::fixed("Share", false));
        }
        if crate::ui::term::is_tty() {
            cols.push(TableCol::path("Project"));
        } else {
            cols.push(TableCol::fixed("Project", false));
        }

        let rows: Vec<Vec<String>> = items
            .iter()
            .map(|f| {
                let status = if f.present {
                    format!("{} {}", Badge::Ok.styled(rich), dim("present"))
                } else {
                    format!("{} {}", Badge::Warn.styled(rich), tint(WARN, "missing"))
                };
                let mut row = vec![size(f.bytes), f.sessions.to_string(), status];
                if show_bar {
                    let ratio = if max_bytes > 0 {
                        f.bytes as f64 / max_bytes as f64
                    } else {
                        0.0
                    };
                    row.push(cli_ui::bar(ratio, 10, true));
                }
                row.push(f.project.clone());
                row
            })
            .collect();
        let rendered = if crate::ui::term::is_tty() {
            cli_ui::table_flex(&cols, &rows, width, rich)
        } else {
            cli_ui::table_flex_uncut(&cols, &rows, width, rich)
        };
        print!("{rendered}");
    };

    match what {
        Storage::List => {
            if force_json {
                print_json(&out);
                return Ok(());
            }
            if folders.is_empty() {
                print!("{}", cli_ui::header("Storage", None, width, rich));
                println!(
                    "{}",
                    cli_ui::empty_state(
                        "No project folders yet.",
                        "Open a workspace with `abyss` to create one.",
                        rich
                    )
                );
                println!();
                return Ok(());
            }
            let total: u64 = folders.iter().map(|f| f.bytes).sum();
            let missing = folders.iter().filter(|f| !f.present).count();
            let folder_word = if folders.len() == 1 {
                "folder"
            } else {
                "folders"
            };
            let sub = if missing > 0 {
                format!(
                    "{} · {} {folder_word} · ! {missing} missing",
                    size(total),
                    folders.len()
                )
            } else {
                format!("{} · {} {folder_word}", size(total), folders.len())
            };
            print!("{}", cli_ui::header("Storage", Some(&sub), width, rich));
            let refs: Vec<&StorageFolder> = folders.iter().collect();
            let max_b = folders.iter().map(|f| f.bytes).max().unwrap_or(0);
            render_table(&refs, max_b);
            if missing > 0 {
                let msg = if missing == 1 {
                    "1 folder belongs to a path that no longer exists — preview: abyss -storage prune --dry-run".to_string()
                } else {
                    format!("{missing} folders belong to paths that no longer exist — preview: abyss -storage prune --dry-run")
                };
                println!("\n{}", cli_ui::notice(Badge::Warn, &msg, rich));
            }
            println!();
        }
        Storage::Prune { dry_run, yes } => {
            let gone: Vec<&StorageFolder> = folders.iter().filter(|f| !f.present).collect();
            if gone.is_empty() {
                if force_json {
                    print_json(
                        &json!({"dry_run": dry_run, "missing": 0, "removed": [], "bytes_freed": 0}),
                    );
                    return Ok(());
                }
                let msg = "Nothing to prune: every project folder's path still exists.";
                println!("{}", cli_ui::notice(Badge::Ok, msg, rich));
                return Ok(());
            }
            let sessions: usize = gone.iter().map(|f| f.sessions).sum();
            let bytes: u64 = gone.iter().map(|f| f.bytes).sum();
            if dry_run {
                if force_json {
                    print_json(&json!({
                        "dry_run": true,
                        "missing": gone.len(),
                        "sessions": sessions,
                        "bytes": bytes,
                        "folders": gone,
                    }));
                    return Ok(());
                }
                print!(
                    "{}",
                    cli_ui::header(
                        "Storage prune",
                        Some("dry run · nothing deleted"),
                        width,
                        rich
                    )
                );
                let max_b = gone.iter().map(|f| f.bytes).max().unwrap_or(0);
                render_table(&gone, max_b);
                let sess_word = if sessions == 1 { "session" } else { "sessions" };
                println!(
                    "\n{}\n",
                    cli_ui::hint(
                        &format!(
                            "Would free {} · {sessions} {sess_word} · run: abyss -storage prune --yes",
                            size(bytes)
                        ),
                        rich
                    )
                );
                return Ok(());
            }

            if !yes {
                print!(
                    "{}",
                    cli_ui::header(
                        "Prune Storage",
                        Some(&format!("{} missing · {}", gone.len(), size(bytes))),
                        width,
                        rich
                    )
                );
                let max_b = gone.iter().map(|f| f.bytes).max().unwrap_or(0);
                render_table(&gone, max_b);
                println!();
                print!(
                    "  {} Delete {} ({}): {} {}, undo history, memory and grants? {} ",
                    Badge::Warn.styled(rich),
                    if gone.len() == 1 {
                        "this folder".to_string()
                    } else {
                        format!("these {} folders", gone.len())
                    },
                    size(bytes),
                    sessions,
                    if sessions == 1 { "session" } else { "sessions" },
                    dim("[y/N]")
                );
                use std::io::Write;
                let _ = std::io::stdout().flush();
                let mut answer = String::new();
                let _ = std::io::stdin().read_line(&mut answer);
                if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                    println!("{}", cli_ui::hint("Nothing was deleted.", rich));
                    return Ok(());
                }
            }

            let names: Vec<String> = gone.iter().map(|f| f.folder.clone()).collect();
            let out = d.call(|id| Command::StoragePrune {
                id,
                folders: names.clone(),
            })?;
            if force_json {
                print_json(&out);
                return Ok(());
            }
            let pruned: StoragePruned = serde_json::from_value(out).map_err(|e| e.to_string())?;
            let done_msg = format!(
                "Deleted {} {}, {} freed.",
                pruned.removed.len(),
                if pruned.removed.len() == 1 {
                    "folder"
                } else {
                    "folders"
                },
                size(pruned.bytes_freed)
            );
            println!("{}", cli_ui::notice(Badge::Ok, &done_msg, rich));
            for kept in &pruned.kept {
                println!(
                    "{}",
                    cli_ui::notice(
                        Badge::Warn,
                        &format!("Kept projects/{}: {}", kept.folder, kept.reason),
                        rich
                    )
                );
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Providers
// ---------------------------------------------------------------------------

fn credentials(out: &Value) {
    if out["credentials"]["state"] == "unavailable" {
        let note = out["credentials"]["note"].as_str().unwrap_or("");
        if cli_ui::is_rich() {
            println!(
                "{}\n",
                cli_ui::notice(
                    Badge::Fail,
                    &format!("Credentials unavailable — {note}"),
                    true
                )
            );
        } else {
            println!("CREDENTIALS UNAVAILABLE {note}\n");
        }
    }
}

fn key_word(entry: &Value) -> (&'static str, ansi::Ink, Option<String>) {
    let note = entry["key_note"].as_str().map(String::from);
    match entry["key_state"].as_str() {
        Some("present") => ("key set", OK, None),
        Some("missing") => ("key missing", REMOVED, note),
        Some("unavailable") => ("key unavailable", REMOVED, note),
        _ => ("no key needed", MUTED, None),
    }
}

pub fn providers(out: &Value, force_json: bool) {
    if force_json {
        print_json(out);
        return;
    }
    let rich = cli_ui::is_rich();
    let width = cli_ui::cols();
    let configured = out["providers"].as_array().cloned().unwrap_or_default();
    let default_name = configured
        .iter()
        .find(|p| p["default"].as_bool().unwrap_or(false))
        .and_then(|p| p["name"].as_str());
    let sub = match (configured.is_empty(), default_name) {
        (true, _) => None,
        (false, Some(def)) => Some(format!("{} configured · default {def}", configured.len())),
        (false, None) => Some(format!("{} configured", configured.len())),
    };
    print!(
        "{}",
        cli_ui::header("Providers", sub.as_deref(), width, rich)
    );
    credentials(out);

    if configured.is_empty() {
        println!(
            "{}",
            cli_ui::empty_state(
                "No providers configured yet.",
                "Add one with `abyss -provider add <name> -key <key>`.",
                rich
            )
        );
    } else {
        let name_w = configured
            .iter()
            .map(|p| ansi::width(p["name"].as_str().unwrap_or("?")))
            .max()
            .unwrap_or(8)
            .max(8);
        let rows: Vec<Vec<String>> = configured
            .iter()
            .map(|p| {
                let name = p["name"].as_str().unwrap_or("?");
                let is_default = p["default"].as_bool().unwrap_or(false);
                let (key_str, key_tint, _) = key_word(p);
                let badge = if is_default {
                    Badge::Active
                } else if key_tint == REMOVED {
                    Badge::Fail
                } else if key_str == "no key needed" {
                    Badge::Info
                } else {
                    Badge::Ok
                };
                let status = if is_default {
                    format!("{ACCENT}default{RESET}")
                } else if rich {
                    format!("{key_tint}{key_str}{RESET}")
                } else {
                    key_str.to_string()
                };
                let count = p["models"].as_array().map(|m| m.len()).unwrap_or(0);
                let model_col = if count == 1 {
                    "1 model".to_string()
                } else {
                    format!("{count} models")
                };
                // Keep the full scheme (http:// vs https://) per owner choice.
                let base_url = p["base_url"].as_str().unwrap_or("");
                let name_cell = if is_default && rich {
                    format!("{} {BOLD}{TEXT}{name}{RESET}", badge.styled(true))
                } else {
                    format!("{} {name}", badge.styled(rich))
                };
                vec![name_cell, status, dim(base_url), dim(&model_col)]
            })
            .collect();
        print!(
            "{}",
            cli_ui::table_flex(
                &[
                    TableCol::fixed("Name", false),
                    TableCol::fixed("Status", false),
                    TableCol::path("Endpoint"),
                    TableCol::fixed("Models", true),
                ],
                &rows,
                width,
                rich
            )
        );
        for p in &configured {
            if let (_, _, Some(note)) = key_word(p) {
                let name = p["name"].as_str().unwrap_or("?");
                print!(
                    "{}",
                    cli_ui::status_row_wrap(Badge::Fail, name, &note, name_w, width, rich)
                );
            }
        }
        println!(
            "\n{}",
            cli_ui::hint(
                "models: abyss -provider models <name> · default: abyss -provider default <name> · --json",
                rich
            )
        );
    }

    services(out);

    let presets = out["presets"]
        .as_array()
        .map(|v| v.as_slice())
        .unwrap_or(&[]);
    if !presets.is_empty() {
        println!("{}", cli_ui::section("Available Presets", width, rich));
        let key_w = presets
            .iter()
            .map(|p| ansi::width(p["name"].as_str().unwrap_or("?")))
            .max()
            .unwrap_or(10)
            .max(10);
        for p in presets {
            print!(
                "{}",
                cli_ui::kv_wrap(
                    p["name"].as_str().unwrap_or("?"),
                    p["key_hint"].as_str().unwrap_or(""),
                    key_w,
                    width,
                    rich
                )
            );
        }
        println!(
            "\n{}",
            cli_ui::hint(
                "Add a provider: abyss -provider add <name> -key <key>",
                rich
            )
        );
    }
    println!();
}

fn serves(s: &Value) -> String {
    let mut serves = Vec::new();
    for service in ["search", "fetch"] {
        let kept: Vec<&str> = s["routes"][service]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let route = s[service]["route"].as_str();
        let others: Vec<&str> = kept.iter().copied().filter(|r| Some(*r) != route).collect();
        let also = if others.is_empty() {
            String::new()
        } else {
            format!(", also kept: {}", others.join(", "))
        };
        match (s[service].is_null(), route) {
            (false, Some(route)) => serves.push(format!("{service} ({route}{also})")),
            (false, None) => serves.push(service.to_string()),
            (true, _) if !kept.is_empty() => {
                serves.push(format!("{service} off (kept: {})", kept.join(", ")))
            }
            (true, _) => {}
        }
    }
    serves.join(", ")
}

fn services(out: &Value) {
    let rich = cli_ui::is_rich();
    let width = cli_ui::cols();
    println!("{}", cli_ui::section("Search & Fetch", width, rich));
    let list = out["services"].as_array().cloned().unwrap_or_default();
    let label_w = list
        .iter()
        .map(|s| ansi::width(s["name"].as_str().unwrap_or("?")))
        .max()
        .unwrap_or(10)
        .max(10);
    for s in &list {
        let keys = match key_word(s) {
            (_, _, Some(note)) => note,
            ("no key needed", ..) => "no key needed".into(),
            _ => format!("{} key(s)", s["keys"].as_u64().unwrap_or(0)),
        };
        let detail = format!("{}  {keys}", serves(s));
        print!(
            "{}",
            cli_ui::status_row_wrap(
                Badge::Info,
                s["name"].as_str().unwrap_or("?"),
                &detail,
                label_w,
                width,
                rich
            )
        );
    }
    for (label, service) in [("web search", "search"), ("web fetch", "fetch")] {
        let now = out["web"][service].as_str().unwrap_or("");
        let badge = if now.starts_with("unavailable") || now.is_empty() {
            Badge::Inactive
        } else {
            Badge::Active
        };
        print!(
            "{}",
            cli_ui::status_row_wrap(badge, label, now, label_w, width, rich)
        );
    }
    if list.is_empty() {
        println!(
            "{}",
            cli_ui::hint(
                "Add one in Settings › Connections (Add connection → Search & Fetch)",
                rich
            )
        );
    }
}

pub fn provider_added(out: &Value) {
    let name = out["added"].as_str().unwrap_or("?");
    let base = out["base_url"].as_str().unwrap_or("?");
    let model = out["model"]
        .as_str()
        .map(|m| format!(" · tested with {m}"))
        .unwrap_or_default();
    let msg = format!("Added {name} at {base}{model}.");
    let rich = cli_ui::is_rich();
    println!("{}", cli_ui::notice(Badge::Ok, &msg, rich));
    if out["default"].as_bool().unwrap_or(false) {
        println!("{}", cli_ui::hint("New sessions will use it.", rich));
    }
}

pub fn provider_removed(name: &str) {
    let msg =
        format!("Removed {name}. Its key is still stored — `abyss -provider key add` replaces it.");
    println!("{}", cli_ui::notice(Badge::Ok, &msg, cli_ui::is_rich()));
}

pub fn provider_key_stored(name: &str, held: u64) {
    let msg = format!(
        "Stored the key for {name} encrypted in ~/.atoryn/abyssal/secrets.vault (0600, key in ~/.atoryn/abyssal/master.key)."
    );
    let rich = cli_ui::is_rich();
    println!("{}", cli_ui::notice(Badge::Ok, &msg, rich));
    if held > 1 {
        println!(
            "{}",
            cli_ui::hint(
                &format!("{name} now holds {held} keys. A rate-limited one rotates automatically."),
                rich
            )
        );
    }
}

pub fn provider_keys(name: &str, out: &Value, force_json: bool) {
    if force_json {
        print_json(out);
        return;
    }
    let total = out["total"].as_u64().unwrap_or(0);
    let ready = out["ready"].as_u64().unwrap_or(0);
    let keys = out["keys"].as_array().cloned().unwrap_or_default();
    let rich = cli_ui::is_rich();
    let width = cli_ui::cols();
    print!(
        "{}",
        cli_ui::header(
            &format!("Keys · {name}"),
            Some(&format!("{total} key(s) · {ready} usable now")),
            width,
            rich
        )
    );
    if keys.is_empty() {
        println!(
            "{}",
            cli_ui::empty_state(
                "No keys stored for this provider.",
                &format!("Add one with `abyss -provider key add {name} <key>`."),
                rich
            )
        );
    } else {
        let rows: Vec<Vec<String>> = keys
            .iter()
            .map(|k| {
                vec![
                    format!("#{}", k["position"].as_u64().unwrap_or(0)),
                    k["name"].as_str().unwrap_or("default").to_string(),
                    cli_ui::code(k["masked"].as_str().unwrap_or("?"), rich),
                ]
            })
            .collect();
        print!(
            "{}",
            cli_ui::table_flex(
                &[
                    TableCol::fixed("Pos", true),
                    TableCol::fixed("Name", false),
                    TableCol::id("Key"),
                ],
                &rows,
                width,
                rich
            )
        );
    }
    println!();
}

pub fn provider_key_dropped(name: &str, position: usize, remaining: u64) {
    let msg = format!("Removed key #{position}. {name} now holds {remaining} key(s).");
    println!("{}", cli_ui::notice(Badge::Ok, &msg, cli_ui::is_rich()));
}

pub fn provider_default(name: &str) {
    println!(
        "{}",
        cli_ui::notice(
            Badge::Ok,
            &format!("New sessions will use {name}."),
            cli_ui::is_rich()
        )
    );
}

pub fn provider_timeout(name: &str, seconds: Option<u64>) {
    let msg = match seconds {
        Some(s) => format!("{name} calls may now take up to {s}s."),
        None => format!("{name} is back to the default timeout."),
    };
    println!("{}", cli_ui::notice(Badge::Ok, &msg, cli_ui::is_rich()));
}

pub fn provider_test(out: &Value) {
    let provider = out["provider"].as_str().unwrap_or("?");
    let msg = if let Some(m) = out["model"].as_str() {
        format!("{provider} · {m} — works.")
    } else {
        let count = out["models_count"].as_u64().unwrap_or(0);
        format!("{provider} — connection verified ({count} models available).")
    };
    println!("{}", cli_ui::notice(Badge::Ok, &msg, cli_ui::is_rich()));
}

pub fn provider_new_store(set_aside: &str) {
    let msg = format!(
        "The old credential store was set aside in {set_aside}. Add keys again in Settings › Connections or with abyss -provider key add <name> <key>."
    );
    println!("{}", cli_ui::notice(Badge::Ok, &msg, cli_ui::is_rich()));
}

pub fn provider_dryrun(out: &Value, force_json: bool) {
    if force_json {
        print_json(out);
        return;
    }
    let rich = cli_ui::is_rich();
    let url = out["url"].as_str().unwrap_or("?");
    let body = serde_json::to_string_pretty(&out["body"]).unwrap_or_default();
    let timeout_line = match out["timeout"].as_u64() {
        Some(s) => format!("Time allowed: {s}s. Nothing was sent."),
        None => "Time allowed: the default. Nothing was sent.".to_string(),
    };
    let width = cli_ui::cols();
    print!(
        "{}",
        cli_ui::header("Provider Dry Run", Some("nothing sent"), width, rich)
    );
    if rich {
        println!("  {ACCENT}{BOLD}POST{RESET} {TEXT}{url}{RESET}");
    } else {
        println!("  POST {url}");
    }
    let headers = out["headers"].as_array().cloned().unwrap_or_default();
    if !headers.is_empty() {
        println!("{}", cli_ui::section("Headers", width, rich));
        let key_w = headers
            .iter()
            .map(|h| ansi::width(h["header"].as_str().unwrap_or("?")))
            .max()
            .unwrap_or(14)
            .max(12);
        for h in &headers {
            println!(
                "{}",
                cli_ui::kv(
                    h["header"].as_str().unwrap_or("?"),
                    h["value"].as_str().unwrap_or("?"),
                    key_w,
                    rich
                )
            );
        }
    }
    println!("{}", cli_ui::section("Payload", width, rich));
    for line in cli_ui::highlight_code("json", &body, rich).lines() {
        println!("  {line}");
    }
    println!("\n{}\n", cli_ui::hint(&timeout_line, rich));
}

// ---------------------------------------------------------------------------
// Models & Settings
// ---------------------------------------------------------------------------

pub fn models(out: &Value, active_model: Option<&str>, filter: Option<&str>, force_json: bool) {
    let all: Vec<String> = out["available"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let needle = filter
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let mut shown: Vec<String> = all
        .iter()
        .filter(|id| {
            needle
                .as_deref()
                .is_none_or(|q| id.to_ascii_lowercase().contains(q))
        })
        .cloned()
        .collect();
    if let Some(act) = active_model {
        if let Some(pos) = shown.iter().position(|m| m == act) {
            let item = shown.remove(pos);
            shown.insert(0, item);
        }
    }

    if force_json {
        print_json(&json!({
            "provider": out["provider"],
            "active": active_model,
            "filter": filter,
            "total": all.len(),
            "available": shown,
        }));
        return;
    }

    let rich = cli_ui::is_rich();
    if shown.is_empty() {
        let msg = if let Some(q) = filter {
            format!("No models match {q:?}.")
        } else {
            "That provider lists no models.".to_string()
        };
        println!("{}", cli_ui::empty_state(&msg, "", rich));
        return;
    }
    if !rich {
        for m in &shown {
            let mark = if active_model == Some(m.as_str()) {
                "*"
            } else {
                " "
            };
            println!("{mark} {m}");
        }
        return;
    }
    let width = cli_ui::cols();
    let provider = out["provider"].as_str().unwrap_or("");
    let count_lbl = if needle.is_some() {
        format!("{} of {} available", shown.len(), all.len())
    } else {
        format!("{} available", all.len())
    };
    let sub = if provider.is_empty() {
        count_lbl
    } else {
        format!("{provider} · {count_lbl}")
    };
    print!("{}", cli_ui::header("Models", Some(&sub), width, true));
    for m in &shown {
        let is_active = active_model == Some(m.as_str());
        let (display_id, is_free) = match m.strip_suffix(":free") {
            Some(base) => (base, true),
            None => (m.as_str(), false),
        };
        let free_tag = if is_free {
            format!("  {OK}free{RESET}")
        } else {
            String::new()
        };
        if is_active {
            println!(
                "  {} {BOLD}{TEXT}{display_id}{RESET}  {ACCENT}active{RESET}{free_tag}",
                Badge::Active.styled(true)
            );
        } else {
            println!(
                "  {} {TEXT}{display_id}{RESET}{free_tag}",
                Badge::Inactive.styled(true)
            );
        }
    }
    println!(
        "\n{}\n",
        cli_ui::hint(
            "Pick interactively: abyss -model  ·  Set: abyss -model set <id>  ·  --json",
            true
        )
    );
}

pub fn setting_changed(key: &str, previous: &str, out: &Value, force_json: bool) {
    if force_json {
        print_json(out);
        return;
    }
    settings(out, false);
    let new_val = crate::ui::panels::value_of(&out["settings"], key);
    let rich = cli_ui::is_rich();
    let msg = if rich {
        format!("{key}  {MUTED}{previous}{RESET} {ACCENT}→{RESET} {BOLD}{TEXT}{new_val}{RESET}  {FAINT}(workspace){RESET}")
    } else {
        format!("{key}  {previous} -> {new_val}  (workspace)")
    };
    println!("{}\n", cli_ui::notice(Badge::Ok, &msg, rich));
}

pub fn settings(out: &Value, force_json: bool) {
    if force_json {
        print_json(out);
        return;
    }
    let s = &out["settings"];
    let model = s["model"].as_str().unwrap_or("(none chosen)");
    let provider = s["provider"].as_str().unwrap_or("(no provider)");
    let rich = cli_ui::is_rich();
    let width = cli_ui::cols();

    print!(
        "{}",
        cli_ui::header(
            "Settings",
            Some(&format!("{model} · {provider}")),
            width,
            rich
        )
    );

    let knobs = out["knobs"].as_array().map(|v| v.as_slice()).unwrap_or(&[]);
    let label_w = knobs
        .iter()
        .map(|k| {
            ansi::width(
                k["label"]
                    .as_str()
                    .unwrap_or(k["key"].as_str().unwrap_or("")),
            )
        })
        .max()
        .unwrap_or(18)
        .max(14);
    let mut missing: Vec<(&str, &str)> = Vec::new();
    let mut active_rows: Vec<(String, String, String)> = Vec::new();
    for knob in knobs {
        let key = knob["key"].as_str().unwrap_or("");
        let label = knob["label"].as_str().unwrap_or(key);
        let entry = out["suppressed"]
            .as_array()
            .and_then(|l| l.iter().find(|x| x["key"].as_str() == Some(key)));
        let reason = entry.and_then(|x| x["reason"].as_str()).unwrap_or("");
        match entry.map(|x| x["permanent"].as_bool().unwrap_or(false)) {
            Some(true) => missing.push((label, reason)),
            Some(false) => {
                active_rows.push((label.to_string(), "—".to_string(), format!("({reason})")));
            }
            None => {
                let val = crate::ui::panels::value_of(s, key);
                let src = if val == "provider default" {
                    String::new()
                } else {
                    "workspace".to_string()
                };
                active_rows.push((label.to_string(), val, src));
            }
        }
    }
    let val_w = active_rows
        .iter()
        .map(|(_, v, _)| ansi::width(v))
        .max()
        .unwrap_or(16)
        .max(12);
    for (label, val, src) in &active_rows {
        let lpad = " ".repeat(label_w.saturating_sub(ansi::width(label)));
        let vpad = " ".repeat(val_w.saturating_sub(ansi::width(val)));
        if rich {
            let vink = if val == "—" || val == "provider default" {
                FAINT
            } else {
                ACCENT
            };
            let stag = if src.is_empty() {
                String::new()
            } else {
                format!("  {FAINT}{src}{RESET}")
            };
            println!("  {MUTED}{label}{lpad}{RESET}  {vink}{val}{RESET}{vpad}{stag}");
        } else if src.is_empty() {
            println!("  {label}{lpad}  {val}");
        } else {
            println!("  {label}{lpad}  {val}{vpad}  {src}");
        }
    }
    if !missing.is_empty() {
        println!("{}", cli_ui::section("Not on this provider", width, rich));
        for (label, reason) in missing {
            let lpad = " ".repeat(label_w.saturating_sub(ansi::width(label)));
            if rich {
                println!("  {FAINT}{label}{lpad}  {reason}{RESET}");
            } else {
                println!("  {label}{lpad}  {reason}");
            }
        }
    }
    if let Some(ceiling) = out["max_output_ceiling"].as_u64() {
        println!(
            "\n{}",
            cli_ui::hint(
                &format!("max_output ceiling for this model: {ceiling}"),
                rich
            )
        );
    }
    println!(
        "\n{}\n",
        cli_ui::hint(
            "Change workspace setting: abyss -set <key>=<value>  ·  Global: abyss -config  ·  --json",
            rich
        )
    );
}

// ---------------------------------------------------------------------------
// Capabilities (`-skills`, `-mcp`)
// ---------------------------------------------------------------------------

pub fn capabilities(
    group: &str,
    operation: &str,
    result: &Value,
    force_json: bool,
) -> Result<(), String> {
    let rich = cli_ui::is_rich();
    if force_json || !rich {
        print_json(result);
        return Ok(());
    }
    print!(
        "{}",
        render_capabilities_rich(group, operation, result, cli_ui::cols())
    );
    Ok(())
}

fn render_capabilities_rich(group: &str, operation: &str, result: &Value, width: usize) -> String {
    let mut out = String::new();
    match (group, operation) {
        ("skills", "list" | "reload") => {
            let skills = result["skills"]
                .as_array()
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            out.push_str(&cli_ui::header(
                "Skills",
                Some(&format!("{} available", skills.len())),
                width,
                true,
            ));
            if skills.is_empty() {
                out.push_str(&cli_ui::empty_state(
                    "No skills installed.",
                    "Install one with `abyss -skills install <source>`.",
                    true,
                ));
                out.push('\n');
            } else {
                let rows: Vec<Vec<String>> = skills
                    .iter()
                    .map(|s| {
                        let id = s["id"]
                            .as_str()
                            .or_else(|| s["name"].as_str())
                            .unwrap_or("?");
                        let scope = s["scope"].as_str().unwrap_or("user");
                        let active = result["active"]
                            .as_array()
                            .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(id)));
                        let status = if active {
                            format!("{} {}", Badge::Active.styled(true), tint(ACCENT, "active"))
                        } else {
                            format!("{} {}", Badge::Ok.styled(true), dim("enabled"))
                        };
                        let desc = s["description"]
                            .as_str()
                            .unwrap_or("")
                            .lines()
                            .next()
                            .unwrap_or("");
                        vec![id.to_string(), dim(scope), status, dim(desc)]
                    })
                    .collect();
                out.push_str(&cli_ui::table_flex(
                    &[
                        TableCol::id("Skill"),
                        TableCol::fixed("Scope", false),
                        TableCol::fixed("Status", false),
                        TableCol::wrap("Description"),
                    ],
                    &rows,
                    width,
                    true,
                ));
            }
            out.push('\n');
            out.push_str(&cli_ui::hint(
                "Inspect a skill: abyss -skills show <id>  ·  Raw JSON: --json",
                true,
            ));
            out.push_str("\n\n");
        }
        ("skills", "show") => {
            let title = result["skill"]["id"]
                .as_str()
                .or_else(|| result["skill"]["name"].as_str())
                .or_else(|| result["skill"].as_str())
                .unwrap_or("Skill");
            let scope = result["skill"]["scope"].as_str();
            out.push_str(&cli_ui::header(title, scope, width, true));
            if let Some(content) = result["content"].as_str() {
                for line in markdown::render(content.trim(), cli_ui::inner_width(width)) {
                    out.push_str(&format!("  {line}\n"));
                }
            }
            out.push('\n');
        }
        ("mcp", "list" | "status" | "reload") => {
            let servers = result["servers"]
                .as_array()
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            out.push_str(&cli_ui::header(
                "MCP Servers",
                Some(&format!("{} configured", servers.len())),
                width,
                true,
            ));
            if servers.is_empty() {
                out.push_str(&cli_ui::empty_state(
                    "No MCP servers configured.",
                    "Add one with `abyss -mcp add <id> <command>`.",
                    true,
                ));
                out.push('\n');
            } else {
                let rows: Vec<Vec<String>> = servers
                    .iter()
                    .map(|s| {
                        let id = s["id"]
                            .as_str()
                            .or_else(|| s["server_id"].as_str())
                            .unwrap_or("?");
                        let state = s["status"]
                            .as_str()
                            .or_else(|| s["state"].as_str())
                            .unwrap_or("idle");
                        let status = match state {
                            "connected" | "ready" | "authenticated" => {
                                format!("{} {}", Badge::Active.styled(true), tint(ACCENT, state))
                            }
                            "untrusted" | "auth-pending" | "pending" => {
                                format!("{} {}", Badge::Warn.styled(true), tint(WARN, state))
                            }
                            "error" | "failed" | "invalid-config" => {
                                format!("{} {}", Badge::Fail.styled(true), tint(REMOVED, state))
                            }
                            _ => format!("{} {}", Badge::Inactive.styled(true), dim(state)),
                        };
                        let source = s["source"].as_str().unwrap_or("user");
                        vec![id.to_string(), status, dim(source)]
                    })
                    .collect();
                out.push_str(&cli_ui::table_flex(
                    &[
                        TableCol::id("Server"),
                        TableCol::fixed("Status", false),
                        TableCol::fixed("Source", false),
                    ],
                    &rows,
                    width,
                    true,
                ));
            }
            if let Some(errors) = result["errors"].as_array() {
                for err in errors {
                    let msg = err
                        .as_str()
                        .map(String::from)
                        .unwrap_or_else(|| err.to_string());
                    out.push_str(&cli_ui::notice(Badge::Fail, &msg, true));
                    out.push('\n');
                }
            }
            out.push('\n');
            out.push_str(&cli_ui::hint(
                "Validate config: abyss -mcp validate  ·  Raw JSON: --json",
                true,
            ));
            out.push_str("\n\n");
        }
        ("mcp", "validate") => {
            let valid = result["valid"].as_bool().unwrap_or(false);
            if valid {
                out.push_str(&cli_ui::notice(
                    Badge::Ok,
                    "MCP configuration is valid.",
                    true,
                ));
            } else {
                out.push_str(&cli_ui::notice(
                    Badge::Fail,
                    "MCP configuration is invalid.",
                    true,
                ));
            }
            out.push('\n');
        }
        ("mcp", "disconnect") => {
            let id = result["server_id"].as_str().unwrap_or("server");
            out.push_str(&cli_ui::notice(
                Badge::Ok,
                &format!("Disconnected MCP server {id}."),
                true,
            ));
            out.push('\n');
        }
        ("mcp", "token" | "secret") => {
            let id = result["server_id"].as_str().unwrap_or("server");
            out.push_str(&cli_ui::notice(
                Badge::Ok,
                &format!("Stored credential for MCP server {id}."),
                true,
            ));
            out.push('\n');
        }
        ("mcp", "prompts") => {
            let id = result["server_id"].as_str().unwrap_or("server");
            let prompts = result["prompts"]
                .as_array()
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            out.push_str(&cli_ui::header("MCP Prompts", Some(id), width, true));
            if prompts.is_empty() {
                out.push_str(&cli_ui::empty_state(
                    "No prompts exposed by this server.",
                    "",
                    true,
                ));
                out.push('\n');
            } else {
                let rows: Vec<Vec<String>> = prompts
                    .iter()
                    .map(|p| {
                        vec![
                            p["name"].as_str().unwrap_or("?").to_string(),
                            dim(p["description"].as_str().unwrap_or("")),
                        ]
                    })
                    .collect();
                out.push_str(&cli_ui::table_flex(
                    &[TableCol::id("Prompt"), TableCol::wrap("Description")],
                    &rows,
                    width,
                    true,
                ));
            }
            out.push('\n');
        }
        _ => {
            if let Some(updated) = result["updated"].as_str() {
                let scope = result["scope"].as_str().unwrap_or("user");
                out.push_str(&cli_ui::notice(
                    Badge::Ok,
                    &format!("Updated {updated} ({scope} scope)."),
                    true,
                ));
                out.push('\n');
                if result["approval_required"].as_bool() == Some(true) {
                    out.push_str(&cli_ui::hint(
                        &format!("Approve before connecting: abyss -mcp approve {updated}"),
                        true,
                    ));
                    out.push('\n');
                }
                if result["reload_required"].as_bool() == Some(true) {
                    out.push_str(&cli_ui::hint("Reload to apply changes.", true));
                    out.push('\n');
                }
            } else if result["imported"].as_bool() == Some(true) {
                let scope = result["scope"].as_str().unwrap_or("user");
                out.push_str(&cli_ui::notice(
                    Badge::Ok,
                    &format!("Imported configuration into {scope} scope."),
                    true,
                ));
                out.push('\n');
            } else {
                let pretty = serde_json::to_string_pretty(result).unwrap_or_default();
                out.push_str(&cli_ui::highlight_code("json", &pretty, true));
                out.push('\n');
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

pub fn config(words: &[String], force_json: bool) -> Result<(), String> {
    use abyssalengine::settings::configuration::{Configuration, FIELDS, FILE};
    let home = abyssalengine::store::Db::home_dir().map_err(|e| e.to_string())?;
    let args: Vec<_> = words.iter().map(String::as_str).collect();
    let rich = cli_ui::is_rich();
    let width = cli_ui::cols();

    match args.as_slice() {
        [] => {
            if force_json {
                print_json(&json!({
                    "home": home.display().to_string(),
                    "config_file": home.join(FILE).display().to_string(),
                    "credentials": "secrets.vault (encrypted, key in ~/.atoryn/abyssal/master.key)",
                }));
                return Ok(());
            }
            print!("{}", cli_ui::header("Configuration", None, width, rich));
            print!(
                "{}",
                cli_ui::kv_wrap("Home", &home.display().to_string(), 13, width, rich)
            );
            print!(
                "{}",
                cli_ui::kv_wrap(
                    "Config file",
                    &home.join(FILE).display().to_string(),
                    13,
                    width,
                    rich
                )
            );
            print!(
                "{}",
                cli_ui::kv_wrap(
                    "Credentials",
                    "secrets.vault (encrypted, key in ~/.atoryn/abyssal/master.key)",
                    13,
                    width,
                    rich
                )
            );
            println!(
                "\n{}\n",
                cli_ui::hint(
                    "Inspect: abyss -config show  ·  Validate: abyss -config check  ·  --json",
                    rich
                )
            );
            Ok(())
        }
        ["check"] => {
            Configuration::load(&home).map_err(|e| e.to_string())?;
            let carried = Configuration::carried_fixed(&home).map_err(|e| e.to_string())?;
            if force_json {
                print_json(&json!({"valid": true, "ignored_constants": carried}));
                return Ok(());
            }
            if carried.is_empty() {
                println!(
                    "{}",
                    cli_ui::notice(Badge::Ok, "Configuration is valid.", rich)
                );
            } else {
                let msg = format!(
                    "Configuration is valid. Abyssal's own constants were ignored and cannot be changed: {}",
                    carried.join(", ")
                );
                println!("{}", cli_ui::notice(Badge::Warn, &msg, rich));
            }
            Ok(())
        }
        ["show"] => {
            let cfg = Configuration::load(&home).map_err(|e| e.to_string())?;
            let text = cfg.display_toml().map_err(|e| e.to_string())?;
            if force_json {
                print_json(&json!({"toml": text}));
                return Ok(());
            }
            println!("{}", cli_ui::highlight_code("toml", &text, rich));
            Ok(())
        }
        ["defaults"] => {
            let text = Configuration::reference();
            if force_json {
                print_json(&json!({"toml": text}));
                return Ok(());
            }
            println!("{}", cli_ui::highlight_code("toml", &text, rich));
            Ok(())
        }
        ["explain", key] => {
            let loaded = Configuration::load(&home).map_err(|e| e.to_string())?;
            match loaded.explain(key) {
                Ok(text) => {
                    if force_json {
                        print_json(&json!({"key": key, "explanation": text}));
                        return Ok(());
                    }
                    print!(
                        "{}",
                        cli_ui::header("Config Explain", Some(key), width, rich)
                    );
                    for line in text.lines() {
                        if rich {
                            println!("  {TEXT}{line}{RESET}");
                        } else {
                            println!("  {line}");
                        }
                    }
                    println!();
                    Ok(())
                }
                Err(_) => {
                    let keys: Vec<&str> = FIELDS.iter().map(|f| f.key).collect();
                    let dym = cli_ui::suggest(key, &keys, 3);
                    let extra = dym
                        .first()
                        .map(|first| ("Explain", format!("abyss -config explain {first}")));
                    let err_rich = std::io::IsTerminal::is_terminal(&std::io::stderr())
                        && ansi::depth() != ansi::Depth::None;
                    eprint!(
                        "{}",
                        cli_ui::error_block(
                            "unknown key",
                            key,
                            &dym,
                            None,
                            None,
                            extra.as_ref().map(|(k, v)| (*k, v.as_str())),
                            Some("abyss -config defaults"),
                            err_rich,
                        )
                    );
                    std::process::exit(2);
                }
            }
        }
        ["set", key, value] => {
            let parsed = Configuration::parse_value(key, value).map_err(|e| e.to_string())?;
            Configuration::edit(&home, Some(key), Some(parsed), false, None)
                .map_err(|e| e.to_string())?;
            let msg = format!("Saved {key} to {}.", home.join(FILE).display());
            println!("{}", cli_ui::notice(Badge::Ok, &msg, rich));
            Ok(())
        }
        ["reset", key] => {
            Configuration::edit(&home, Some(key), None, false, None).map_err(|e| e.to_string())?;
            let msg = format!("Reset {key} to its default or inheritance.");
            println!("{}", cli_ui::notice(Badge::Ok, &msg, rich));
            Ok(())
        }
        ["format"] => {
            Configuration::edit(&home, None, None, false, None).map_err(|e| e.to_string())?;
            let msg = format!(
                "Formatted {} with grouped settings. Existing values were preserved.",
                home.join(FILE).display()
            );
            println!("{}", cli_ui::notice(Badge::Ok, &msg, rich));
            Ok(())
        }
        _ => {
            let sub = args.first().copied().unwrap_or("");
            let dym = cli_ui::suggest(sub, crate::args::CONFIG_SUBS, 3);
            let err_rich = std::io::IsTerminal::is_terminal(&std::io::stderr())
                && ansi::depth() != ansi::Depth::None;
            eprint!(
                "{}",
                cli_ui::error_block(
                    "unknown sub-command",
                    &format!("-config {sub}"),
                    &dym,
                    Some(&crate::args::CONFIG_SUBS.join(" ")),
                    None,
                    None,
                    Some("abyss -config -h"),
                    err_rich,
                )
            );
            std::process::exit(2);
        }
    }
}

// ---------------------------------------------------------------------------
// Doctor
// ---------------------------------------------------------------------------

fn escape_is_problem(escape: &abyssalengine::proto::Escape) -> bool {
    escape.id != "container_daemon"
}

fn short_provider_error(err: &str) -> String {
    if let Some(pos) = err.find("HTTP 401") {
        let rest = &err[pos..];
        if rest.to_ascii_lowercase().contains("revoked") {
            return "401 · key invalid or revoked".into();
        }
        return "401 · key invalid".into();
    }
    if let Some(pos) = err.find("HTTP 403") {
        return format!("403 · access denied ({})", ansi::truncate(&err[pos..], 48));
    }
    if let Some(pos) = err.find("HTTP ") {
        return ansi::truncate(&err[pos..], 64);
    }
    err.to_string()
}

fn format_model_count(total: u64) -> String {
    if total >= 1000 {
        format!("{:.1}k models", total as f64 / 1000.0)
    } else if total == 1 {
        "1 model".to_string()
    } else {
        format!("{total} models")
    }
}

/// Returns `Ok(true)` when there are zero hard problems (`×`), `Ok(false)` when
/// at least one check failed (caller exits with code 1). Conditional warnings
/// (`!`) keep exit 0.
pub fn doctor(
    d: &mut Driver,
    project: &str,
    verbose: bool,
    force_json: bool,
) -> Result<bool, String> {
    let _quiet = if !force_json {
        crate::ui::term::Quiet::enter_discarding().ok()
    } else {
        None
    };
    let mut problems = 0usize;
    let mut warnings = 0usize;
    let rich = cli_ui::is_rich() && !force_json;
    let width = cli_ui::cols();

    // Attention entries: (badge, label, summary, fix_line)
    let mut attention: Vec<(Badge, String, String, String)> = Vec::new();
    let mut provider_ok: Vec<(String, String)> = Vec::new();
    let mut total_models: u64 = 0;

    let session = d.open(project)?;
    let sandbox = d.engine.sandbox_of(session).map_err(|e| e.to_string())?;
    let report = sandbox.report();
    let sandbox_summary = if report.enforced {
        format!("landlock abi {}, enforced", report.abi)
    } else {
        problems += 1;
        let reason = report.reason.clone().unwrap_or_default();
        attention.push((
            Badge::Fail,
            "sandbox".into(),
            format!("not enforced · {reason}"),
            "check kernel Landlock/sandbox support for this system".into(),
        ));
        "not enforced".into()
    };
    for escape in &report.escapes {
        let problem = escape_is_problem(escape);
        if problem {
            problems += 1;
        } else {
            warnings += 1;
        }
        let summary = if verbose {
            escape.detail.clone()
        } else if escape.id == "container_daemon" {
            "docker.sock reachable (root daemon)".into()
        } else {
            escape.detail.clone()
        };
        let fix = if verbose {
            escape.fix.clone()
        } else if escape.id == "container_daemon" {
            "leave the docker group, or stop the daemon while using Abyssal · details: abyss -doctor -v"
                .into()
        } else {
            escape.fix.clone()
        };
        attention.push((
            if problem { Badge::Fail } else { Badge::Warn },
            "sandbox".into(),
            summary,
            fix,
        ));
    }

    let list = d.call(|id| Command::ProviderList { id })?;
    let configured = list["providers"].as_array().cloned().unwrap_or_default();
    let total_providers = configured.len();
    if configured.is_empty() {
        problems += 1;
        attention.push((
            Badge::Fail,
            "providers".into(),
            "none configured".into(),
            "abyss -provider add <name> -key <key>".into(),
        ));
    }
    let mut provider_json = Vec::new();
    for p in configured {
        let name = p["name"].as_str().unwrap_or("?").to_string();
        if let (_, _, Some(note)) = key_word(&p) {
            problems += 1;
            let quoted = if name.contains(' ') {
                format!("\"{name}\"")
            } else {
                name.clone()
            };
            attention.push((
                Badge::Fail,
                name.clone(),
                note.clone(),
                format!("abyss -provider key add {quoted} <key>"),
            ));
            provider_json.push(json!({"name": name, "ok": false, "error": note}));
            continue;
        }
        let sp = if force_json {
            None
        } else {
            Some(cli_ui::InlineSpinner::start(&format!("Checking {name}…")))
        };
        let res = d.call(|id| Command::ProviderTest {
            id,
            name: name.clone(),
            model: None,
        });
        if let Some(s) = sp {
            s.stop();
        }
        match res {
            Ok(out) => {
                let detail = if let Some(m) = out["model"].as_str().filter(|s| !s.is_empty()) {
                    m.to_string()
                } else if let Some(c) = out["models_count"].as_u64() {
                    total_models += c;
                    format!("{c} models")
                } else {
                    String::new()
                };
                provider_ok.push((name.clone(), detail.clone()));
                provider_json.push(json!({"name": name, "ok": true, "detail": detail}));
            }
            Err(e) => {
                problems += 1;
                let summary = if verbose {
                    e.clone()
                } else {
                    short_provider_error(&e)
                };
                let quoted = if name.contains(' ') {
                    format!("\"{name}\"")
                } else {
                    name.clone()
                };
                attention.push((
                    Badge::Fail,
                    name.clone(),
                    summary,
                    format!("abyss -provider key add {quoted} <key>"),
                ));
                provider_json.push(json!({"name": name, "ok": false, "error": e}));
            }
        }
    }

    let mut search_ok = Vec::new();
    let mut fetch_ok = Vec::new();
    let mut svc_json = Vec::new();
    for s in list["services"].as_array().cloned().unwrap_or_default() {
        let name = s["name"].as_str().unwrap_or("?").to_string();
        for service in ["search", "fetch"] {
            if s[service].is_null() {
                continue;
            }
            let sp = if force_json {
                None
            } else {
                Some(cli_ui::InlineSpinner::start(&format!(
                    "Checking {name} ({service})…"
                )))
            };
            let res = d.call(|id| Command::ServiceTest {
                id,
                name: name.clone(),
                service: service.into(),
            });
            if let Some(sp) = sp {
                sp.stop();
            }
            match res {
                Ok(_) => {
                    if service == "search" {
                        search_ok.push(name.clone());
                    } else {
                        fetch_ok.push(name.clone());
                    }
                    svc_json.push(json!({"name": name, "service": service, "ok": true}));
                }
                Err(e) => {
                    problems += 1;
                    attention.push((
                        Badge::Fail,
                        format!("{name} ({service})"),
                        if verbose {
                            e.clone()
                        } else {
                            short_provider_error(&e)
                        },
                        "check credentials in Settings › Connections".into(),
                    ));
                    svc_json
                        .push(json!({"name": name, "service": service, "ok": false, "error": e}));
                }
            }
        }
    }
    let web_search = list["web"]["search"].as_str().unwrap_or("");
    let web_fetch = list["web"]["fetch"].as_str().unwrap_or("");

    if force_json {
        print_json(&json!({
            "version": abyssalengine::DISPLAY_VERSION,
            "workspace": project,
            "healthy": problems == 0,
            "problems": problems,
            "warnings": warnings,
            "sandbox": {"enforced": report.enforced, "abi": report.abi, "escapes": report.escapes},
            "providers": provider_json,
            "services": svc_json,
            "web": {"search": web_search, "fetch": web_fetch},
        }));
        return Ok(problems == 0);
    }

    let right_summary = match (problems, warnings) {
        (0, 0) => format!("{} {}", Badge::Ok.styled(rich), tint(OK, "healthy")),
        (0, w) => format!(
            "{} {}",
            Badge::Warn.styled(rich),
            tint(WARN, &format!("{w} warning"))
        ),
        (p, 0) => format!(
            "{} {}",
            Badge::Fail.styled(rich),
            tint(REMOVED, &format!("{p} failed"))
        ),
        (p, w) => format!(
            "{} {} {FAINT}·{RESET} {} {}",
            Badge::Fail.styled(rich),
            tint(REMOVED, &format!("{p} failed")),
            Badge::Warn.styled(rich),
            tint(WARN, &format!("{w} warning"))
        ),
    };
    let right_plain = match (problems, warnings) {
        (0, 0) => "✓ healthy".to_string(),
        (0, w) => format!("! {w} warning"),
        (p, 0) => format!("× {p} failed"),
        (p, w) => format!("× {p} failed · ! {w} warning"),
    };
    print!(
        "{}",
        cli_ui::header_with_right(
            "Diagnostics",
            Some(abyssalengine::DISPLAY_VERSION),
            Some(if rich { &right_summary } else { &right_plain }),
            width,
            rich
        )
    );

    if !attention.is_empty() {
        // Hard failures (`×`) always sit above conditional warnings (`!`).
        attention.sort_by_key(|(b, _, _, _)| if *b == Badge::Fail { 0 } else { 1 });
        println!("{}", cli_ui::section("Needs attention", width, rich));
        let label_w = attention
            .iter()
            .map(|(_, l, _, _)| ansi::width(l))
            .max()
            .unwrap_or(12)
            .max(12);
        let detail_col = 4 + label_w + 2;
        let fix_indent = " ".repeat(detail_col);
        for (badge, label, summary, fix) in &attention {
            print!(
                "{}",
                cli_ui::status_row_wrap(*badge, label, summary, label_w, width, rich)
            );
            let avail = width.saturating_sub(detail_col + 7).max(20);
            for (i, line) in ansi::wrap(fix, avail).iter().enumerate() {
                let tag = if i == 0 { "fix  " } else { "     " };
                if rich {
                    println!(
                        "{fix_indent}{FAINT}{tag}{RESET}{MUTED}{}{RESET}",
                        line.trim_end()
                    );
                } else {
                    println!("{fix_indent}{tag}{}", line.trim_end());
                }
            }
        }
    }

    println!("{}", cli_ui::section("Healthy", width, rich));
    let hw = 12usize;
    print!(
        "{}",
        cli_ui::status_row_wrap(Badge::Ok, "workspace", project, hw, width, rich)
    );
    if report.enforced {
        print!(
            "{}",
            cli_ui::status_row_wrap(Badge::Ok, "sandbox", &sandbox_summary, hw, width, rich)
        );
    }
    if !provider_ok.is_empty() {
        if verbose {
            let pw = provider_ok
                .iter()
                .map(|(n, _)| ansi::width(n))
                .max()
                .unwrap_or(hw)
                .max(hw);
            for (name, detail) in &provider_ok {
                let msg = if detail.is_empty() {
                    "reachable".to_string()
                } else {
                    format!("reachable · {detail}")
                };
                print!(
                    "{}",
                    cli_ui::status_row_wrap(Badge::Ok, name, &msg, pw, width, rich)
                );
            }
        } else {
            let summary = if total_models > 0 {
                format!(
                    "{}/{} reachable · {}",
                    provider_ok.len(),
                    total_providers,
                    format_model_count(total_models)
                )
            } else {
                format!("{}/{} reachable", provider_ok.len(), total_providers)
            };
            print!(
                "{}",
                cli_ui::status_row_wrap(Badge::Ok, "providers", &summary, hw, width, rich)
            );
        }
    }
    if !search_ok.is_empty() {
        print!(
            "{}",
            cli_ui::status_row_wrap(Badge::Ok, "search", &search_ok.join(" · "), hw, width, rich)
        );
    }
    if !fetch_ok.is_empty() {
        print!(
            "{}",
            cli_ui::status_row_wrap(Badge::Ok, "fetch", &fetch_ok.join(" · "), hw, width, rich)
        );
    }
    let using_parts = [
        (!web_search.is_empty() && !web_search.starts_with("unavailable"))
            .then(|| format!("search {web_search}")),
        (!web_fetch.is_empty() && !web_fetch.starts_with("unavailable"))
            .then(|| format!("fetch {web_fetch}")),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    if !using_parts.is_empty() {
        print!(
            "{}",
            cli_ui::status_row_wrap(Badge::Active, "using", &using_parts, hw, width, rich)
        );
    }

    if !verbose && !provider_ok.is_empty() {
        println!(
            "\n{}",
            cli_ui::hint(
                "Details for every provider: abyss -doctor -v  ·  Raw JSON: --json",
                rich
            )
        );
    }
    println!();
    Ok(problems == 0)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const FORBIDDEN_GLYPHS: &[char] = &['◆', '◇', '✗', '⚠'];

    fn assert_no_forbidden(s: &str) {
        let plain = ansi::plain(s);
        for &g in FORBIDDEN_GLYPHS {
            assert!(
                !plain.contains(g),
                "output must not contain forbidden glyph '{g}': {plain:?}"
            );
        }
    }

    #[test]
    fn a_connection_says_what_it_serves_and_the_routes_it_keeps() {
        let router = json!({"search":{"added":1,"route":"ag"},"fetch":null,
            "routes":{"search":["ag","glm"],"fetch":["exa"]}});
        assert_eq!(
            serves(&router),
            "search (ag, also kept: glm), fetch off (kept: exa)"
        );
        let tavily = json!({"search":{"added":1,"route":null},"fetch":{"added":2,"route":null},
            "routes":{"search":[],"fetch":[]}});
        assert_eq!(serves(&tavily), "search, fetch");
    }

    #[test]
    fn session_branch_info_formats_compactly() {
        let single = json!({
            "id": 1,
            "active_branch": "main",
            "branch_count": 1,
            "branches": [{"branch_id": "main", "label": "current", "active": true}]
        });
        assert_eq!(format_session_branch_info(&single), "main");

        let multi = json!({
            "id": 2,
            "active_branch": "b1",
            "branch_count": 3,
            "branches": [
                {"branch_id": "main", "label": "primary session", "active": false},
                {"branch_id": "b1", "label": "fix auth", "active": true},
                {"branch_id": "b2", "label": "alt", "active": false}
            ]
        });
        assert_eq!(format_session_branch_info(&multi), "b1 +2");
    }

    #[test]
    fn layered_help_compact_all_and_topics_render_cleanly() {
        let compact = render_help_compact(96, 30, true);
        let compact_tall = render_help_compact(96, 44, true);
        let all_rich = render_help_all_rich(100);
        assert_no_forbidden(&compact);
        assert_no_forbidden(&compact_tall);
        assert_no_forbidden(&all_rich);
        assert!(ansi::plain(&compact).contains("abyss -<cmd> -h"));
        assert!(
            ansi::plain(&compact_tall).contains('▄'),
            "tall terminal shows full logo"
        );
        assert!(ansi::plain(&all_rich).contains("abyss -doctor"));
        assert!(ansi::plain(&all_rich).contains("abyss -migrate"));
        assert!(ansi::plain(&compact_tall).contains("abyss -migrate"));
        assert!(ansi::plain(&all_rich).contains("--json"));
        for topic in HELP_TOPICS.iter().filter(|t| **t != "all") {
            let rendered = render_help_topic(topic, 96, true).expect("topic must exist");
            assert_no_forbidden(&rendered);
        }
    }

    #[test]
    fn skills_and_mcp_tables_align_and_show_all_statuses() {
        let skills_out = render_capabilities_rich(
            "skills",
            "list",
            &json!({
                "skills": [
                    {"id": "rust-refactor", "scope": "user", "description": "Refactor Rust safely with full details preserved across wide terminals"},
                    {"id": "builtin-guide", "scope": "product", "description": "Help users configure Abyssal"},
                    {"id": "spelling", "scope": "user", "description": "Quiet one"}
                ],
                "active": ["rust-refactor"]
            }),
            140,
        );
        assert_no_forbidden(&skills_out);
        let skills_plain = ansi::plain(&skills_out);
        assert!(skills_plain.contains("active"));
        assert!(skills_plain.contains("enabled"));
        assert!(!skills_plain.contains("disabled"));
        assert!(skills_plain.contains("wide terminals"));
        let h_rule = skills_plain.lines().nth(2).unwrap().trim_start();
        let t_rule = skills_plain.lines().nth(4).unwrap().trim_start();
        assert_eq!(ansi::width(h_rule), ansi::width(t_rule));

        let mcp_out = render_capabilities_rich(
            "mcp",
            "list",
            &json!({
                "servers": [
                    {"id": "github", "source": "user", "status": "ready"},
                    {"id": "linear", "source": "project", "status": "untrusted"}
                ]
            }),
            100,
        );
        assert_no_forbidden(&mcp_out);
        let mcp_plain = ansi::plain(&mcp_out);
        assert!(mcp_plain.contains("github"));
        assert!(mcp_plain.contains("Source"));
        assert!(mcp_plain.contains("untrusted"));
        assert!(!mcp_plain.contains("Transport") && !mcp_plain.contains("stdio"));
    }

    #[test]
    fn version_target_never_prints_unknown_vendor() {
        assert_eq!(
            display_target("x86_64-unknown-linux-gnu"),
            "x86_64-linux-gnu"
        );
        assert_eq!(
            display_target("x86_64-unknown-linux-musl"),
            "x86_64-linux-musl"
        );
        assert_eq!(
            display_target("aarch64-unknown-linux-gnu"),
            "aarch64-linux-gnu"
        );
        assert_eq!(
            display_target("aarch64-unknown-linux-musl"),
            "aarch64-linux-musl"
        );
        assert_eq!(
            display_target("x86_64-pc-windows-msvc"),
            "x86_64-pc-windows-msvc"
        );
        assert_eq!(
            display_target("aarch64-pc-windows-msvc"),
            "aarch64-pc-windows-msvc"
        );
        assert_eq!(display_target("x86_64-apple-darwin"), "x86_64-apple-darwin");
        assert_eq!(
            display_target("aarch64-apple-darwin"),
            "aarch64-apple-darwin"
        );
        for triple in [
            "x86_64-unknown-linux-gnu",
            "x86_64-unknown-linux-musl",
            "aarch64-unknown-linux-gnu",
            "aarch64-unknown-linux-musl",
            "x86_64-pc-windows-msvc",
            "aarch64-pc-windows-msvc",
            "x86_64-apple-darwin",
            "aarch64-apple-darwin",
        ] {
            assert!(!display_target(triple).contains("unknown"), "{triple}");
        }
    }

    #[test]
    fn doctor_escape_classification_keeps_daemon_socket_as_warning() {
        let escape = |id: &str| abyssalengine::proto::Escape {
            id: id.into(),
            detail: "detail".into(),
            fix: "fix".into(),
        };
        assert!(!escape_is_problem(&escape("container_daemon")));
        assert!(escape_is_problem(&escape("elevated")));
        assert!(escape_is_problem(&escape("confinement-gap")));
    }

    #[test]
    fn short_provider_error_extracts_http_status_clearly() {
        assert_eq!(
            short_provider_error("provider: HTTP 401: invalid or revoked key — check"),
            "401 · key invalid or revoked"
        );
        assert_eq!(
            short_provider_error("provider: HTTP 401: Key invalid: only 1 key"),
            "401 · key invalid"
        );
    }
}
