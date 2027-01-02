//! `abyss` — a local coding CLI.
//!
//! One binary, several faces: the interactive screen ([`ui`]), a one-shot prompt
//! for scripts, the line-delimited JSON host a GUI speaks to ([`host`]), and the
//! `-provider` / `-session` commands. All of them drive the engine
//! through the same protocol; see [`driver`].

mod args;
mod build;
mod driver;
mod handover;
mod host;
mod once;
mod report;
pub mod session_ipc;
mod ui;

use abyssalengine::Command;
use args::{Cmd, Model, Provider, SettingsCmd};

fn main() {
    abyssalengine::platform::at_start();

    let argv: Vec<String> = std::env::args().skip(1).collect();
    let parsed = match args::parse(&argv) {
        Ok(a) => a,
        Err(err) => {
            let rich = !err.no_color
                && std::io::IsTerminal::is_terminal(&std::io::stderr())
                && ui::ansi::depth() != ui::ansi::Depth::None;
            if rich {
                ui::theme::init();
            }
            eprint!("{}", err.render(rich));
            std::process::exit(2);
        }
    };
    if parsed.no_color {
        ui::ansi::set_depth(ui::ansi::Depth::None);
    }
    match run(parsed) {
        Ok(exit_ok) => {
            if !exit_ok {
                std::process::exit(1);
            }
        }
        Err(e) => {
            eprintln!("{}", report::format_runtime_error(&e));
            std::process::exit(1);
        }
    }
}

fn run(args: args::Args) -> Result<bool, String> {
    match args.cmd {
        Cmd::Help { ref topic } => {
            if ui::cli_ui::is_rich() {
                ui::theme::init();
            }
            report::help(topic.as_deref())?;
            return Ok(true);
        }
        Cmd::UpgradeCheck => {
            build::check(args.db.as_deref())?;
            return Ok(true);
        }
        Cmd::Migrate {
            ref from,
            check,
            sync,
            replace_newer,
            ref sessions,
            dry_run,
            yes,
            reset,
            discard,
        } => {
            if ui::cli_ui::is_rich() {
                ui::theme::init();
            }
            let ok = report::migrate(
                from.clone(),
                check,
                sync,
                replace_newer,
                sessions.clone(),
                dry_run,
                yes,
                reset,
                discard,
                args.json,
            )?;
            return Ok(ok);
        }
        Cmd::Version { check_update } => {
            if ui::cli_ui::is_rich() {
                ui::theme::init();
            }
            report::version(check_update, args.json);
            return Ok(true);
        }
        Cmd::SandboxRunner { ref pipe } => {
            abyssalengine::platform::run_sandbox_runner(std::ffi::OsStr::new(pipe))?;
            return Ok(true);
        }
        Cmd::Sandbox(args::SandboxCmd::AccountSetup { ref path }) => {
            abyssalengine::platform::setup_sandbox_account(path)?;
            return Ok(true);
        }
        _ => {}
    }

    let migrate_term = if matches!(args.cmd, Cmd::Ui)
        && args.db.is_none()
        && args.script.is_none()
        && !args.json
        && std::env::var_os("ABYSSAL_HANDOVER").is_none()
        && ui::term::is_tty()
        && std::io::IsTerminal::is_terminal(&std::io::stdin())
    {
        match maybe_prompt_legacy_migration(args.project.as_deref()) {
            Some(term_opt) => term_opt,
            None => return Ok(true),
        }
    } else {
        None
    };
    if matches!(args.cmd, Cmd::Ui | Cmd::Resume { .. }) {
        abyssalengine::platform::reap_exited();
        abyssalengine::platform::prepare_sandbox_account();
    }
    build::adopt(args.db.as_deref())?;
    ui::theme::init();
    let (mut handed, refused) = match handover::take() {
        Ok(handed) => (handed.unwrap_or_default(), None),
        Err(handover::Refused(why)) => (handover::Handover::default(), Some(why)),
    };

    if let Cmd::Config { ref words } = args.cmd {
        report::config(words, args.json)?;
        return Ok(true);
    }
    if let Cmd::Sandbox(what) = args.cmd {
        report::sandbox(what, args.json)?;
        return Ok(true);
    }

    if let Cmd::Capabilities {
        ref group,
        ref words,
    } = args.cmd
    {
        let home = abyssalengine::store::Db::home_dir().map_err(|e| e.to_string())?;
        let project = abyssalengine::platform::canonical(&std::path::PathBuf::from(
            driver::workspace(args.project.clone())?,
        ))
        .map_err(|e| e.to_string())?;
        let config = abyssalengine::settings::configuration::Configuration::load(&home)
            .map_err(|e| e.to_string())?;
        let limits = std::sync::Arc::new(
            abyssalengine::limits::Limits::load(&home).map_err(|e| e.to_string())?,
        );
        let registry = abyssalengine::tools::Registry::new(
            limits,
            std::sync::Arc::new(std::sync::Mutex::new(
                abyssalengine::settings::Settings::empty(),
            )),
        );
        let runtime =
            abyssalengine::capabilities::mcp::Runtime::new().map_err(|e| e.to_string())?;
        let folder = abyssalengine::project::open(&home, &project).map_err(|e| e.to_string())?;
        let cap = abyssalengine::capabilities::Capabilities::open(
            &config,
            &project,
            0,
            folder.join("capabilities.json"),
            runtime,
            None,
        )
        .map_err(|e| e.to_string())?;
        let mut request = abyssalengine::capabilities::manage::Request {
            group: group.clone(),
            operation: words.first().cloned().unwrap_or("list".into()),
            arguments: words.iter().skip(1).cloned().collect(),
        };
        if (request.operation == "token" && request.arguments.len() == 1)
            || (request.operation == "secret" && request.arguments.len() == 2)
        {
            use std::io::Read;
            let mut token = String::new();
            std::io::stdin()
                .take(8193)
                .read_to_string(&mut token)
                .map_err(|e| e.to_string())?;
            request.arguments.push(token.trim_end().into());
        }
        let result = abyssalengine::capabilities::manage::execute(
            &cap,
            &registry,
            &request,
            &std::sync::atomic::AtomicBool::new(false),
            &|_, _| Ok(()),
        );
        let result = match result {
            Ok(v) => v,
            Err(e) => {
                let msg = e.to_string();
                let ops = if group == "skills" {
                    abyssalengine::capabilities::manage::SKILLS_OPS
                } else {
                    abyssalengine::capabilities::manage::MCP_OPS
                };
                if msg.contains("Unknown skills operation") || msg.contains("Unknown MCP operation")
                {
                    let rich = std::io::IsTerminal::is_terminal(&std::io::stderr())
                        && ui::ansi::depth() != ui::ansi::Depth::None;
                    let dym = ui::cli_ui::suggest(&request.operation, ops, 3);
                    let valid = ops.join(" ");
                    let more = format!("abyss -{group} -h");
                    eprint!(
                        "{}",
                        ui::cli_ui::error_block(
                            "unknown operation",
                            &format!("-{group} {}", request.operation),
                            &dym,
                            Some(&valid),
                            None,
                            None,
                            Some(&more),
                            rich,
                        )
                    );
                    std::process::exit(2);
                }
                return Err(msg);
            }
        };
        report::capabilities(group, &request.operation, &result, args.json)?;
        if group == "mcp" && request.operation == "login" {
            let server = request.arguments.first().ok_or("Missing MCP server")?;
            let sp =
                ui::cli_ui::InlineSpinner::start(&format!("Waiting for {server} authentication…"));
            loop {
                std::thread::sleep(std::time::Duration::from_millis(100));
                let status = cap.login_status(server);
                if status["status"] != "auth-pending" {
                    sp.stop();
                    if args.json || !ui::cli_ui::is_rich() {
                        println!("{}", status);
                    } else if status["status"] == "authenticated" {
                        println!(
                            "{}",
                            ui::cli_ui::notice(
                                ui::cli_ui::Badge::Ok,
                                &format!("Authenticated MCP server {server}."),
                                true
                            )
                        );
                    } else {
                        println!(
                            "{}",
                            ui::cli_ui::notice(
                                ui::cli_ui::Badge::Fail,
                                &format!("MCP login status for {server}: {}", status["status"]),
                                true
                            )
                        );
                    }
                    if status["status"] != "authenticated" {
                        return Err("MCP login did not complete".into());
                    }
                    break;
                }
            }
        }
        return Ok(true);
    }

    let options = driver::Options {
        db: args.db.clone(),
        read_only: args.read_only,
        one_shot: matches!(args.cmd, Cmd::Once { .. }),
        script: args.script.clone(),
        request_next: handed.window.as_ref().map(|w| w.request_next),
    };
    let usage_monitor = !args.json
        && matches!(
            &args.cmd,
            Cmd::Usage(args::UsageCmd::All { plain: false, .. })
        )
        && ui::term::is_tty()
        && std::io::IsTerminal::is_terminal(&std::io::stdin());
    let handover_ui = (matches!(args.cmd, Cmd::Ui | Cmd::Resume { .. }) || usage_monitor)
        && (handed.window.is_some() || refused.is_some());
    let (mut d, early_term) = if handover_ui {
        let background = handed.window.as_ref().and_then(|w| w.background);
        ui::start_driver_with_loading(options, background)?
    } else {
        (driver::Driver::start(options)?, None)
    };
    let early_term = early_term.or(migrate_term);
    if let Some(window) = &handed.window {
        d.adopt_children(&window.children);
    }
    let tasks = std::mem::take(&mut handed.tasks);
    let tasks = if matches!(args.cmd, Cmd::Detached { .. } | Cmd::Host) {
        tasks
    } else {
        let rich = ui::cli_ui::is_rich();
        for error in d.engine.adopt_tasks(tasks) {
            if rich {
                eprintln!(
                    "{}",
                    ui::cli_ui::notice(ui::cli_ui::Badge::Warn, &error, true)
                );
            } else {
                eprintln!("abyss: {error}");
            }
        }
        Vec::new()
    };

    match args.cmd {
        Cmd::Help { .. }
        | Cmd::Version { .. }
        | Cmd::Migrate { .. }
        | Cmd::UpgradeCheck
        | Cmd::SandboxRunner { .. } => {
            unreachable!("answered above")
        }

        Cmd::Host => {
            let project = args.project.map(|p| p.to_string_lossy().into_owned());
            if let Some(why) = &refused {
                eprintln!("abyss: the previous host's handover was not read: {why}");
            }
            host::run(d, project, handed.sessions, tasks, handed.input)?;
            Ok(true)
        }

        Cmd::Detached { session } => {
            let project = driver::workspace(args.project)?;
            if let Some(why) = &refused {
                eprintln!("abyss: the previous host's handover was not read: {why}");
            }
            host::detached(d, project, session, handed.sessions, tasks, handed.owners)?;
            Ok(true)
        }

        Cmd::Ui => {
            let project = driver::workspace(args.project)?;
            ui::run_with_term(d, project, None, None, handed.window, refused, early_term)?;
            Ok(true)
        }

        Cmd::Resume { session, branch } => {
            let session_exists_in_abyssal =
                matches!(ui::picker::session_project(&mut d, session), Ok(Some(_)));
            if !session_exists_in_abyssal {
                if let Some(legacy_home) = abyssalengine::store::identity::legacy_rune_home() {
                    if let Some(found) =
                        abyssalengine::store::identity::find_legacy_session(&legacy_home, session)
                    {
                        let tail = abyssalengine::store::identity::load_legacy_transcript_tail(
                            &legacy_home,
                            &found,
                            12,
                        );
                        let rich = ui::cli_ui::is_rich();
                        let width = ui::cli_ui::cols();
                        if rich {
                            eprint!(
                                "{}",
                                ui::cli_ui::header(
                                    &format!("Session #{session}"),
                                    Some("read-only legacy Rune"),
                                    width,
                                    true,
                                )
                            );
                            eprintln!(
                                "{}",
                                ui::cli_ui::kv(
                                    "Source",
                                    &legacy_home.display().to_string(),
                                    10,
                                    true
                                )
                            );
                            eprintln!(
                                "{}",
                                ui::cli_ui::kv(
                                    "Title",
                                    if found.title.is_empty() {
                                        "(untitled)"
                                    } else {
                                        &found.title
                                    },
                                    10,
                                    true,
                                )
                            );
                            eprintln!("{}", ui::cli_ui::kv("Project", &found.project, 10, true));
                            if !tail.is_empty() {
                                eprintln!(
                                    "{}",
                                    ui::cli_ui::section("Recent messages", width, true)
                                );
                                for line in tail {
                                    eprintln!("  {line}");
                                }
                            }
                            eprintln!(
                                "\n{}",
                                ui::cli_ui::notice(
                                    ui::cli_ui::Badge::Info,
                                    &format!(
                                        "Nothing was copied. Run `abyss -migrate` to copy Rune data before resuming session #{session}."
                                    ),
                                    true,
                                )
                            );
                        } else {
                            eprintln!(
                                "Session #{session} was not found in Abyssal's store, but was found (read-only) in legacy Rune storage ({}):",
                                legacy_home.display()
                            );
                            eprintln!(
                                "  Title:   {}",
                                if found.title.is_empty() {
                                    "(untitled)"
                                } else {
                                    &found.title
                                }
                            );
                            eprintln!("  Project: {}", found.project);
                            if !tail.is_empty() {
                                eprintln!("  Recent messages (read-only preview):");
                                for line in tail {
                                    eprintln!("    {line}");
                                }
                            }
                            eprintln!(
                                "Nothing was copied or modified. Run `abyss -migrate` to copy your Rune data non-destructively into Abyssal before resuming session #{session}."
                            );
                        }
                        return Ok(false);
                    }
                }
            }
            let project = match driver::workspace(args.project) {
                Ok(project) => project,
                Err(err) => match ui::picker::session_project(&mut d, session) {
                    Ok(Some(belongs)) => belongs,
                    _ => return Err(err),
                },
            };
            let during_update = handed.window.is_some() || refused.is_some();
            let Some((project, term)) =
                ui::picker::resume_workspace(&mut d, session, project, during_update, early_term)?
            else {
                return Ok(true);
            };
            match term {
                Some(term) => ui::run_with_term(
                    d,
                    project,
                    Some(session),
                    branch,
                    handed.window,
                    refused,
                    Some(term),
                )?,
                None => ui::run(d, project, Some(session), branch, handed.window, refused)?,
            }
            Ok(true)
        }

        Cmd::Once { text } => {
            let project = driver::workspace(args.project)?;
            once::run(d, project, text)?;
            Ok(true)
        }

        Cmd::Tools { ref name } => {
            let out = d.call(|id| Command::ToolList { id })?;
            let ok = report::tools(&out, name.as_deref(), args.json);
            Ok(ok)
        }

        Cmd::Usage(cmd) => {
            report::usage(&mut d, cmd, args.json, early_term)?;
            Ok(true)
        }

        Cmd::Session(what) => match what {
            args::Session::List => {
                let project = driver::workspace(args.project.clone()).ok();
                if ui::term::is_tty() && !args.json {
                    let picked = ui::picker::pick(&mut d, project.as_deref())?;
                    if let Some((session_id, branch_id, term)) = picked {
                        let project = ui::draw::run_with_loading_transition(
                            Some(&term),
                            "Loading workspace…",
                            std::time::Duration::ZERO,
                            std::time::Duration::ZERO,
                            || match ui::picker::session_project(&mut d, session_id)
                                .ok()
                                .flatten()
                            {
                                Some(belongs) => {
                                    driver::workspace(Some(std::path::PathBuf::from(&belongs)))
                                        .or(Ok(belongs))
                                }
                                None => driver::workspace(args.project),
                            },
                        )?;
                        ui::run_with_term(
                            d,
                            project,
                            Some(session_id),
                            branch_id,
                            None,
                            None,
                            Some(term),
                        )?;
                    }
                    Ok(true)
                } else {
                    report::session(&mut d, what, args.project, args.json)?;
                    Ok(true)
                }
            }
            _ => {
                report::session(&mut d, what, args.project, args.json)?;
                Ok(true)
            }
        },
        Cmd::Storage(what) => {
            report::storage(&mut d, what, args.json)?;
            Ok(true)
        }

        Cmd::Provider(what) => {
            match what {
                Provider::List => {
                    let out = d.call(|id| Command::ProviderList { id })?;
                    report::providers(&out, args.json);
                }
                Provider::Add {
                    name,
                    preset,
                    base_url,
                    key_name,
                    key,
                    model,
                } => {
                    if !ui::cli_ui::is_rich() {
                        eprintln!("Testing {name} before storing anything…");
                    }
                    let sp = ui::cli_ui::InlineSpinner::start(&format!(
                        "Testing {name} before storing…"
                    ));
                    let res = d.call(|id| Command::ProviderAdd {
                        id,
                        name,
                        preset,
                        base_url,
                        key_name,
                        key,
                        model,
                        dialect: None,
                    });
                    sp.stop();
                    report::provider_added(&res?);
                }
                Provider::Remove { name } => {
                    d.call(|id| Command::ProviderRemove {
                        id,
                        name: name.clone(),
                    })?;
                    report::provider_removed(&name);
                }
                Provider::Key { name, key } => {
                    let out = d.call(|id| Command::ProviderKey {
                        id,
                        name: name.clone(),
                        key_name: None,
                        key,
                    })?;
                    report::provider_key_stored(&name, out["keys"].as_u64().unwrap_or(1));
                }
                Provider::Timeout { name, seconds } => {
                    d.call(|id| Command::ProviderTimeout {
                        id,
                        name: name.clone(),
                        seconds,
                    })?;
                    report::provider_timeout(&name, seconds);
                }
                Provider::DryRun { name, model } => {
                    let out = d.call(|id| Command::ProviderDryRun { id, name, model })?;
                    report::provider_dryrun(&out, args.json);
                }
                Provider::Keys { name } => {
                    let out = d.call(|id| Command::ProviderKeys {
                        id,
                        name: name.clone(),
                    })?;
                    report::provider_keys(&name, &out, args.json);
                }
                Provider::NewStore { confirmed: false } => {
                    return Err(
                        "this sets Abyssal's credential store and its master.key aside into the \
                         backups folder and starts with no keys — every key must be added again. \
                         Restoring the matching master.key or secrets.vault from a backup keeps \
                         them instead. To go ahead: abyss -provider new-store --yes"
                            .into(),
                    );
                }
                Provider::NewStore { confirmed: true } => {
                    let out = d.call(|id| Command::CredentialsNew { id })?;
                    report::provider_new_store(
                        out["set_aside"].as_str().unwrap_or("the backups folder"),
                    );
                }
                Provider::DropKey { name, position } => {
                    let out = d.call(|id| Command::ProviderDropKey {
                        id,
                        name: name.clone(),
                        position,
                    })?;
                    report::provider_key_dropped(
                        &name,
                        position,
                        out["keys"].as_u64().unwrap_or(0),
                    );
                }
                Provider::Default { name } => {
                    d.call(|id| Command::ProviderDefault {
                        id,
                        name: name.clone(),
                    })?;
                    report::provider_default(&name);
                }
                Provider::Test { name, model } => {
                    let sp = ui::cli_ui::InlineSpinner::start(&format!("Testing {name}…"));
                    let res = d.call(|id| Command::ProviderTest { id, name, model });
                    sp.stop();
                    report::provider_test(&res?);
                }
                Provider::Models { name } => {
                    let sp =
                        ui::cli_ui::InlineSpinner::start(&format!("Fetching models from {name}…"));
                    let res = d.call(|id| Command::ProviderModels { id, name });
                    sp.stop();
                    report::models(&res?, None, None, args.json);
                }
            }
            Ok(true)
        }

        Cmd::Model(_) | Cmd::Settings(_) => {
            let project = driver::workspace(args.project)?;
            let session = session_here(&mut d, &project)?;
            let (list_models, filter, update) = match args.cmd {
                Cmd::Model(Model::List { ref filter }) => (true, filter.clone(), None),
                Cmd::Model(Model::Set { id }) => (false, None, Some(("model".into(), id))),
                Cmd::Settings(SettingsCmd::Show) => (false, None, None),
                Cmd::Settings(SettingsCmd::Set { key, value }) => (false, None, Some((key, value))),
                _ => unreachable!("settings/model handler"),
            };

            let (out, previous_val) = if let Some(session) = session {
                let prev = if let Some((ref k, _)) = update {
                    let before = d.call(|id| Command::SettingsGet { id, session })?;
                    Some(ui::panels::value_of(&before["settings"], k))
                } else {
                    None
                };
                let out = match update.clone() {
                    Some((key, value)) => d.call(|id| Command::SettingsSet {
                        id,
                        session,
                        key,
                        value,
                    })?,
                    None => d.call(|id| Command::SettingsGet { id, session })?,
                };
                (out, prev)
            } else {
                let opened = d.call(|id| Command::DraftOpen {
                    id,
                    project: project.clone(),
                    token: None,
                })?;
                let mut draft: abyssalengine::store::drafts::Draft =
                    serde_json::from_value(opened["draft"].clone())
                        .map_err(|error| error.to_string())?;
                let prev = update.as_ref().map(|(k, _)| {
                    let cur = serde_json::to_value(&draft.composer.settings).unwrap_or_default();
                    ui::panels::value_of(&cur, k)
                });
                let changed = update.is_some();
                let (key, value) = update
                    .clone()
                    .map_or((None, String::new()), |(key, value)| (Some(key), value));
                let out = d.call(|id| Command::DraftSettings {
                    id,
                    draft: Box::new(draft.clone()),
                    key,
                    value,
                    provider: None,
                    custom: false,
                })?;
                if changed {
                    draft.composer.settings = serde_json::from_value(out["settings"].clone())
                        .map_err(|error| error.to_string())?;
                    draft.composer.preference_changed = true;
                    d.call(|id| Command::DraftSave {
                        id,
                        base: draft.composer.revision,
                        composer: Box::new(draft.composer.clone()),
                        draft: Box::new(draft),
                    })?;
                }
                (out, prev)
            };

            if list_models {
                let active = out["settings"]["model"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                let provider = out["provider"].as_str().unwrap_or_default().to_string();
                let sp =
                    ui::cli_ui::InlineSpinner::start(&format!("Fetching models from {provider}…"));
                let res = d.call(|id| Command::ProviderModels {
                    id,
                    name: provider.clone(),
                });
                sp.stop();
                let models_out = res?;
                if ui::cli_ui::is_rich() && !args.json && filter.is_none() {
                    let available: Vec<String> = models_out["available"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default();
                    if let Some(chosen) = ui::model_picker::pick(&provider, available, active)? {
                        let before = ui::panels::value_of(&out["settings"], "model");
                        let saved = save_model(&mut d, &project, session, &chosen)?;
                        report::setting_changed("model", &before, &saved, args.json);
                    }
                } else {
                    report::models(&models_out, active.as_deref(), filter.as_deref(), args.json);
                }
            } else if let Some((ref key, _)) = update {
                let prev = previous_val.as_deref().unwrap_or("provider default");
                report::setting_changed(key, prev, &out, args.json);
            } else {
                report::settings(&out, args.json);
            }
            Ok(true)
        }

        Cmd::Capabilities { .. } | Cmd::Config { .. } | Cmd::Sandbox(_) => {
            unreachable!("handled before engine startup")
        }

        Cmd::Doctor { verbose } => {
            let project = driver::workspace(args.project)?;
            let healthy = report::doctor(&mut d, &project, verbose, args.json)?;
            Ok(healthy)
        }
    }
}

fn save_model(
    d: &mut driver::Driver,
    project: &str,
    session: Option<i64>,
    model_id: &str,
) -> Result<serde_json::Value, String> {
    if let Some(session) = session {
        d.call(|id| Command::SettingsSet {
            id,
            session,
            key: "model".into(),
            value: model_id.into(),
        })
    } else {
        let opened = d.call(|id| Command::DraftOpen {
            id,
            project: project.into(),
            token: None,
        })?;
        let mut draft: abyssalengine::store::drafts::Draft =
            serde_json::from_value(opened["draft"].clone()).map_err(|e| e.to_string())?;
        let out = d.call(|id| Command::DraftSettings {
            id,
            draft: Box::new(draft.clone()),
            key: Some("model".into()),
            value: model_id.into(),
            provider: None,
            custom: false,
        })?;
        draft.composer.settings =
            serde_json::from_value(out["settings"].clone()).map_err(|e| e.to_string())?;
        draft.composer.preference_changed = true;
        d.call(|id| Command::DraftSave {
            id,
            base: draft.composer.revision,
            composer: Box::new(draft.composer.clone()),
            draft: Box::new(draft),
        })?;
        Ok(out)
    }
}

/// Returns `Some(optional_term)` to continue launching Abyssal (reusing the
/// wizard's `Term` so there is never a blank screen or stdin probe race), or
/// `None` if the user pressed `Esc` to exit.
fn maybe_prompt_legacy_migration(
    project: Option<&std::path::Path>,
) -> Option<Option<ui::term::Term>> {
    use abyssalengine::store::{identity, Db};
    let Some(src) = identity::legacy_rune_home() else {
        return Some(None);
    };
    let Ok(dst) = Db::home_dir() else {
        return Some(None);
    };
    let info = identity::check_migration(&src, &dst);
    if !info.legacy_valid
        || info.destination_initialized
        || info.destination_foreign
        || info.dismissal_marked
    {
        return Some(None);
    }
    match ui::migrate_ui::run_interactive(&info, project, true, true) {
        (ui::migrate_ui::MigrateOutcome::Dismissed, _, kept_term) => {
            let _ = identity::dismiss_migration(&dst);
            if kept_term.is_none() {
                println!(
                    "{}",
                    ui::cli_ui::notice(
                        ui::cli_ui::Badge::Info,
                        "Starting fresh. Run `abyss -migrate` anytime if you change your mind.",
                        ui::cli_ui::is_rich(),
                    )
                );
            }
            Some(kept_term)
        }
        (ui::migrate_ui::MigrateOutcome::Skipped, _, kept_term) => {
            if kept_term.is_none() {
                println!(
                    "{}",
                    ui::cli_ui::notice(
                        ui::cli_ui::Badge::Info,
                        "Skipped for now. Run `abyss -migrate` anytime to copy your Rune data.",
                        ui::cli_ui::is_rich(),
                    )
                );
            }
            Some(kept_term)
        }
        (
            ui::migrate_ui::MigrateOutcome::Migrated | ui::migrate_ui::MigrateOutcome::Failed,
            _,
            kept_term,
        ) => Some(kept_term),
        (
            ui::migrate_ui::MigrateOutcome::Paused
            | ui::migrate_ui::MigrateOutcome::Discarded
            | ui::migrate_ui::MigrateOutcome::Exit,
            _,
            _,
        ) => None,
    }
}

fn session_here(d: &mut driver::Driver, project: &str) -> Result<Option<i64>, String> {
    match d.newest(project)? {
        Some(id) => d
            .resume(id, Some(project.to_string()))
            .map(|(id, _)| Some(id)),
        None => Ok(None),
    }
}
