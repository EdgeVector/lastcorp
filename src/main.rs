mod access;
mod agent_cli;
mod agent_role;
mod ask;
mod board;
mod board_store;
mod chat;
mod company;
mod config_env;
mod culture;
mod defects;
mod deps;
mod feedback;
mod files;
mod github;
#[cfg(target_os = "macos")]
mod interactive;
mod lastdb;
mod live;
mod log_prune;
mod news;
mod open;
mod phone;
mod process_identity;
mod project;
mod provider_host;
mod provider_outcome;
mod pulls;
mod registry_catalog;
mod router;
mod schemas;
mod secretary;
mod shifts;
mod time_util;
mod tool_mcp;
mod tools;
mod web;
mod work;

use lastdb::{LastDbClient, LastDbError};
use serde_json::{json, Value};
use std::env;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

const HELP: &str = "lastcorp: a company of agents on LastDB.

  lastcorp serve [--port 3000]       run the company and the owner's page
  lastcorp open                      show the Mac app (the first time, fetch it)
  lastcorp files [--port 3001]       view this database's files without running agents
  lastcorp publish-file <name>       save a deliverable from standard input
  lastcorp agents [--active] [--json]
                                     everyone in the company
  lastcorp inspect <id>              one agent, with its notes and mail
  lastcorp send <id> <text> [--subject <s>]
                                     write to an agent (the CEO is `ceo`)
  lastcorp board [<employee>] [--json]
                                     the open cards of everyone, or one board
  lastcorp card <employee> <title>   ask an employee for a piece of work
  lastcorp projects [<employee>] [--json]
                                     the projects that everyone, or one employee, drives
  lastcorp project <employee> <title> <done when>
                                     give the CEO a project
  lastcorp project-review <project> complete|back|drop <why>
                                     decide on a project
  lastcorp mail [--limit N]          the owner's inbox
  lastcorp stop <id>                 stop an agent and everyone under it
  lastcorp charter [--set <file>]    read or replace the company charter
  lastcorp culture [list|<name>|--set <file>]
                                     how the company likes to work
  lastcorp access [full|desk]        what agents may reach on this computer
  lastcorp router [status|probe]     the model provider
  lastcorp tool-mcp                  scoped company tools over stdio
  lastcorp tool <op>                 an agent's tool call (inside a turn only)
  lastcorp provider-host ...         the native helper that runs model turns
  lastcorp schemas | --version

`lastcorp <command> --help` describes one command and runs nothing.";

/// What `lastcorp <command> --help` prints.
fn command_help(command: &str) -> Option<&'static str> {
    Some(match command {
        "serve" => "usage: lastcorp serve [--port 3000]\n\nRun the company and the owner's page on 127.0.0.1. Writes to the database.",
        "files" => "usage: lastcorp files [--port 3001]\n\nView this database's files in a browser without running agents. Reads only.",
        "publish-file" => "usage: lastcorp publish-file <name> < input\n\nSave a deliverable from standard input and print its link as JSON. Writes.",
        "agents" => "usage: lastcorp agents [--active] [--json]\n\nList the company as a table. Reads only.\n  --active  leave out the agents that left\n  --json    print every field as JSON",
        "inspect" => "usage: lastcorp inspect <id>\n\nOne agent with its latest notes and mail, as JSON. Reads only.",
        "send" | "chat" => "usage: lastcorp send <id> <text> [--subject <s>]\n\nWrite to an agent. An agent that left comes back to work. Writes.\nPlace --subject before the id or after the text.\nUse --subject=<s> for subjects starting with a hyphen.\nA message of -- must be the final argument; put --subject before the id.",
        "board" => "usage: lastcorp board [<employee>] [--json]\n\nThe cards on an employee's board: Doing, Waiting, Next, and the newest finished ones. Without\nan employee, every board with cards. Reads only.\n  --json  print every field as JSON",
        "card" => "usage: lastcorp card <employee> \"<title>\"\n\nPut a card in Next on an employee's board and mail it the request. The title is one line of at\nmost 120 characters. The employee plans the work, or answers why it will not do it. Writes.",
        "projects" => "usage: lastcorp projects [<employee>] [--json]\n\nThe projects that an employee drives: in review, active, and the newest finished ones. Without\nan employee, everyone's. Reads only.\n  --json  print every field as JSON",
        "project" => "usage: lastcorp project <employee> \"<title>\" \"<done when>\"\n\nStart a project as the owner, for an employee whose supervisor you are: the CEO. It gets mail.\n<done when> is what will prove that the project is done. For anyone else, ask the CEO. Writes.",
        "project-review" => "usage: lastcorp project-review <project> complete|back|drop \"<why>\"\n\nDecide on a project as the owner, who is the supervisor of the CEO; every other project is decided\nby its own supervisor. The driver gets the reason as mail. Writes.\n  complete  the submitted result is what was wanted\n  back      it is not done yet; <why> says what is missing\n  drop      it will not be done; this also ends a project that was not submitted",
        "mail" => "usage: lastcorp mail [--limit N]\n\nThe newest messages in the owner's inbox (20), as JSON. Reads only; marks nothing read.",
        "stop" => "usage: lastcorp stop <id>\n\nStop an agent and everyone under it. Writes.",
        "charter" => "usage: lastcorp charter [--set <file>]\n\nPrint the company charter. With --set, replace it from a file (writes).",
        "culture" => "usage: lastcorp culture [list|<name>|--set <file>]\n\nPrint the company's culture, which every agent reads at each turn after the charter.\n  list          the ready-made cultures\n  <name>        choose one of them, for example ship (writes)\n  --set <file>  use your own words, at most 4000 bytes (writes)",
        "router" => "usage: lastcorp router [status|probe|order <program>...]\n\nstatus (the default) adds missing providers, refreshes their saved sign-in state without\ncalling a model, and prints the providers and readiness as JSON.\norder puts the named programs (codex, claude, agy, grok) first, in that order (writes).\nAn agent's turn runs on the first one that is signed in and ready.\nprobe calls every enabled provider's model, uses its quota and writes the result.",
        "tool-mcp" => "usage: lastcorp tool-mcp\n\nThe scoped company tools over stdio, for an agent's turn.",
        "provider-host" => "usage: lastcorp provider-host serve|install|status [--data-dir <app-data>]\n\nManage the native helper that runs model turns.",
        "access" => "usage: lastcorp access [full|desk]\n\nWhat an agent may reach on this computer. Without an argument, print it.\n  desk  its own folder and the developer tools of the system (the default)\n  full  everything you can reach in a terminal: all files, your sign-ins, local services\nThe next turn of every agent uses it.",
        // `tool --help` is not here: it prints the agents' own guide.
        "open" => "usage: lastcorp open\n\nShow the Mac app. The first time, download it and put it in ~/Applications.",
        "schemas" => "usage: lastcorp schemas\n\nPrint the app's schemas as JSON. Needs no database.",
        _ => return None,
    })
}

/// The help that the arguments ask for. Where the arguments after the first one are free text
/// or belong to another command, only the first can ask.
fn requested_help(args: &[String]) -> Option<&'static str> {
    let command = args.first()?;
    let rest = &args[1..];
    let searched = match command.as_str() {
        "send" | "chat" | "card" | "project" | "project-review" | "publish-file"
        | "provider-host" => &rest[..rest.len().min(1)],
        _ => rest,
    };
    if searched.iter().any(|a| a == "-h" || a == "--help") {
        command_help(command)
    } else {
        None
    }
}

fn main() {
    if let Err(e) = start() {
        // One readable line, not a debug dump: `lastcorp: <code>: <message>`.
        match e.downcast_ref::<LastDbError>() {
            Some(e) => eprintln!("lastcorp: {}: {}", e.code, e.message),
            None => eprintln!("lastcorp: {e}"),
        }
        std::process::exit(1);
    }
}

fn start() -> Result<(), Box<dyn std::error::Error>> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    #[cfg(target_os = "macos")]
    if supervised() && env::args_os().nth(1).is_none_or(|cmd| cmd == "serve") {
        interactive::background_workers(&mut builder);
    }
    let runtime = builder.enable_all().build()?;
    let result = runtime.block_on(run());
    runtime.shutdown_timeout(Duration::from_millis(500));
    result
}

fn supervised() -> bool {
    env::var("LAST_CORP_SUPERVISED").ok().as_deref() == Some("1")
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    provider_host::initialize_process_identity().map_err(std::io::Error::other)?;
    let args: Vec<String> = env::args().skip(1).collect();
    let subcmd = args.first().map(|s| s.as_str()).unwrap_or("serve");

    // Before everything else: asking for help must never run the command.
    if let Some(help) = requested_help(&args) {
        println!("{help}");
        return Ok(());
    }

    match subcmd {
        "-V" | "--version" | "version" => {
            println!("lastcorp {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        "-h" | "--help" | "help" => {
            println!("{HELP}");
            return Ok(());
        }
        "schemas" => {
            println!("{}", serde_json::to_string_pretty(&schemas::all())?);
            return Ok(());
        }
        // The Mac app is a window around the owner's page. Showing it needs no database.
        "open" => {
            println!("{}", open::command(&args[1..])?);
            return Ok(());
        }
        "access" => {
            let data = provider_host::data_dir(&[])?;
            println!("{}", access::command(&data, &args[1..])?);
            return Ok(());
        }
        // The provider host has no database access. It starts outside the app's sandbox so it
        // can give each model turn its own narrower OS profile.
        "provider-host" => {
            println!(
                "{}",
                serde_json::to_string_pretty(&provider_host::command(&args[1..]).await?)?
            );
            return Ok(());
        }
        // An agent's tool call: a client of the running company, never a database client.
        "tool-mcp" => {
            if args.len() != 1 {
                return Err("usage: lastcorp tool-mcp".into());
            }
            tool_mcp::serve().await?;
            return Ok(());
        }
        "tool" => {
            let result = shifts::tool_client(&args[1..]).await?;
            println!("{}", serde_json::to_string_pretty(&result)?);
            if result["ok"] == false {
                std::process::exit(1);
            }
            return Ok(());
        }
        _ => {}
    }

    let db = LastDbClient::from_env();
    if !matches!(
        subcmd,
        "serve"
            | "files"
            | "publish-file"
            | "agents"
            | "inspect"
            | "send"
            | "chat"
            | "board"
            | "card"
            | "projects"
            | "project"
            | "project-review"
            | "mail"
            | "stop"
            | "charter"
            | "culture"
            | "router"
    ) {
        eprintln!("unknown command `{subcmd}`\n\n{HELP}");
        std::process::exit(2);
    }
    db.check_version().await?;
    match subcmd {
        "serve" => serve(db, &args).await,
        "files" => {
            let port = flag(&args, "--port")
                .map(|v| v.parse::<u16>())
                .transpose()?
                .unwrap_or(3001);
            files::serve(db, port).await?;
            Ok(())
        }
        "publish-file" => {
            use std::io::Read;
            let name = args
                .get(1)
                .ok_or("usage: lastcorp publish-file <name> < input")?;
            let mut bytes = Vec::new();
            std::io::stdin()
                .take((files::MAX_BYTES + 1) as u64)
                .read_to_end(&mut bytes)?;
            let doc = files::save(&db, company::OWNER, name, &bytes).await?;
            print_json(json!({"id": doc.id(), "link":doc.link(), "file":doc}))
        }
        "agents" => {
            let mut agents = company::list_agents(&db).await?;
            if args.iter().any(|a| a == "--active") {
                agents.retain(|a| a.state != company::LEFT);
            }
            if args.iter().any(|a| a == "--json") {
                return print_json(
                    json!({"agents": agents.iter().map(|a| a.view()).collect::<Vec<_>>()}),
                );
            }
            // As wide as the longest id in the list, so that the columns stay straight.
            let width = |ids: &mut dyn Iterator<Item = &str>| {
                ids.map(|id| id.chars().count()).max().unwrap_or(0).max(6)
            };
            let id_width = width(&mut agents.iter().map(|a| a.id.as_str()));
            let parent_width = width(&mut agents.iter().filter_map(|a| a.parent.as_deref()));
            println!(
                "{:<id_width$} {:<9} {:<parent_width$} SUMMARY",
                "AGENT", "STATE", "PARENT"
            );
            for a in agents {
                let summary: String = a.summary.replace('\n', " ").chars().take(70).collect();
                println!(
                    "{:<id_width$} {:<9} {:<parent_width$} {}",
                    a.id,
                    a.state,
                    a.parent.unwrap_or_else(|| "owner".into()),
                    summary
                );
            }
            Ok(())
        }
        "inspect" => {
            let id = args.get(1).ok_or("usage: lastcorp inspect <id>")?;
            let (agent, _) = company::read_agent(&db, id).await?.ok_or("no such agent")?;
            let notes = company::recent_notes(&db, id, 20).await?;
            let mail = company::recent_mail(&db, id, 20).await?;
            print_json(json!({"agent": agent.view(), "notes": notes, "mail": mail}))
        }
        "send" | "chat" => {
            let (id, text, subject) = parse_send_args(&args[1..])?;
            let (agent, _) = company::read_agent(&db, &id)
                .await?
                .ok_or("no such agent")?;
            if agent.state == company::LEFT {
                company::update_agent(&db, &id, |a| {
                    a.state = company::RESTING.into();
                    a.result = None;
                    Ok(())
                })
                .await?;
            }
            let subject = if subject.is_empty() {
                text.chars().take(80).collect()
            } else {
                subject
            };
            let m = company::send(&db, company::OWNER, &id, "message", &subject, &text).await?;
            print_json(json!({"sent": m, "to": id}))
        }
        "board" => {
            let id = args.get(1).filter(|a| !a.starts_with("--"));
            let agents = company::list_agents(&db).await?;
            let cards = match id {
                Some(id) => {
                    if !agents.iter().any(|a| a.id == *id && a.is_employee()) {
                        return Err(format!("no employee `{id}`; see `lastcorp agents`").into());
                    }
                    board::one(&db, id, board::DONE_SHOWN).await?
                }
                None => board::all(&db, board::DONE_ALL).await?,
            };
            let dependencies = board::awaited(&db, &cards).await;
            let warning = dependencies.as_ref().err().map(|e| format!(
                "Waiting dependency validity is unknown: {}. Retry board or inspect the named dependencies before acting on waits.",
                e.message
            ));
            if args.iter().any(|a| a == "--json") {
                let views: Vec<Value> = cards
                    .iter()
                    .map(|c| match &dependencies {
                        Ok((awaited_cards, awaited_projects)) => {
                            board::view_with_wait(c, &agents, awaited_cards, awaited_projects)
                        }
                        Err(_) => {
                            let mut view = board::view(c, &agents);
                            if c.state == board::WAITING {
                                view["nobody_ends_wait"] = Value::Null;
                            }
                            view
                        }
                    })
                    .collect();
                let mut reply = json!({"cards": views});
                if let Some(warning) = warning {
                    reply["waiting_dependency_warning"] = json!(warning);
                }
                return print_json(reply);
            }
            if let Some(warning) = warning {
                eprintln!("{warning}");
            }
            if cards.is_empty() {
                println!("No cards.");
            }
            for a in agents.iter().filter(|a| a.is_employee()) {
                let mine: Vec<_> = cards.iter().filter(|c| c.board == a.id).collect();
                if mine.is_empty() {
                    continue;
                }
                println!("{} ({})", a.name, a.id);
                for card in mine {
                    let line = match &dependencies {
                        Ok((awaited_cards, awaited_projects)) => {
                            board::line(card, &agents, awaited_cards, awaited_projects)
                        }
                        Err(_) => board::line_unknown_wait(card, &agents),
                    };
                    println!("  {line}");
                }
            }
            Ok(())
        }
        "card" => {
            let usage = "usage: lastcorp card <employee> \"<title>\"";
            let id = args.get(1).ok_or(usage)?;
            let title = args.get(2).filter(|_| args.len() == 3).ok_or(usage)?;
            let card = board::Card::new(id, &board::title(title)?);
            print_json(json!({"card": board::ask(&db, company::OWNER, card).await?}))
        }
        "projects" => {
            let id = args.get(1).filter(|a| !a.starts_with("--"));
            let agents = company::list_agents(&db).await?;
            let projects = match id {
                Some(id) => {
                    if !agents.iter().any(|a| a.id == *id && a.is_employee()) {
                        return Err(format!("no employee `{id}`; see `lastcorp agents`").into());
                    }
                    project::one(&db, id, project::DONE_SHOWN).await?
                }
                None => project::all(&db).await?,
            };
            if args.iter().any(|a| a == "--json") {
                return print_json(json!({"projects": project::views(&projects)}));
            }
            if projects.is_empty() {
                println!("No projects.");
            }
            for a in agents.iter().filter(|a| a.is_employee()) {
                let mine: Vec<_> = projects.iter().filter(|p| p.driver == a.id).collect();
                if mine.is_empty() {
                    continue;
                }
                println!("{} ({})", a.name, a.id);
                for p in mine {
                    println!("  {}", project::line(p));
                }
            }
            Ok(())
        }
        "project" => {
            let usage = "usage: lastcorp project <employee> \"<title>\" \"<done when>\"";
            let [_, driver, title, done_when] = args.as_slice() else {
                return Err(usage.into());
            };
            let p = project::checked(driver, company::OWNER, title, done_when.trim(), "")?;
            print_json(json!({"project": project::add(&db, company::OWNER, p).await?}))
        }
        "project-review" => {
            let usage = "usage: lastcorp project-review <project> complete|back|drop \"<why>\"";
            let [_, id, decision, why] = args.as_slice() else {
                return Err(usage.into());
            };
            let decision = project::Decision::parse(decision)?;
            let why = project::reason(why)?;
            let decided = project::review(&db, company::OWNER, id, decision, why).await?;
            print_json(json!({"project": decided}))
        }
        "mail" => {
            let n = flag(&args, "--limit")
                .and_then(|v| v.parse().ok())
                .unwrap_or(20);
            print_json(json!({"mail": company::recent_mail(&db, company::OWNER, n).await?}))
        }
        "stop" => {
            let id = args.get(1).ok_or("usage: lastcorp stop <id>")?;
            let stopped = company::stop_tree(&db, id, company::OWNER).await?;
            let cards = board::hand_over(&db, &stopped, company::OWNER).await?;
            print_json(json!({"stopped": stopped, "cards_moved": cards}))
        }
        "charter" => {
            if let Some(file) = flag(&args, "--set") {
                let text = std::fs::read_to_string(file)?;
                company::set_charter(&db, &text).await?;
            }
            let charter = company::read_charter(&db)
                .await?
                .map(|(t, _)| t)
                .unwrap_or_else(|| company::DEFAULT_CHARTER.into());
            println!("{charter}");
            Ok(())
        }
        "culture" => {
            if let Some(file) = flag(&args, "--set") {
                culture::set_text(&db, &std::fs::read_to_string(file)?).await?;
            } else if let Some(name) = args.get(1) {
                if name == "list" {
                    for p in &culture::PRESETS {
                        println!("{:<12} {}: {}", p.id, p.name, p.tagline);
                    }
                    return Ok(());
                }
                culture::choose(&db, name).await?;
            }
            let culture = culture::read(&db).await?;
            println!("{}\n\n{}", culture.name, culture.text);
            Ok(())
        }
        "router" => {
            let router = router::AgentRouter::new(db.clone());
            match args.get(1).map(String::as_str).unwrap_or("status") {
                "probe" => print_json(json!({"probes": router.probe_all().await?})),
                "order" => print_json(json!({"order": router.set_order(&args[2..]).await?})),
                _ => {
                    let (providers, operational) = router.status().await?;
                    print_json(json!({"providers": providers, "operational": operational}))
                }
            }
        }
        other => {
            eprintln!("unknown command `{other}`\n\n{HELP}");
            std::process::exit(2);
        }
    }
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == name).map(|w| w[1].clone())
}

/// Parse options before the id or after the message, preserving any message text.
fn parse_send_args(args: &[String]) -> Result<(String, String, String), String> {
    const USAGE: &str = "usage: lastcorp send <id> <text> [--subject <s>]";
    let mut subject: Option<String> = None;
    let mut positionals: Vec<String> = Vec::new();
    let mut end_of_options = false;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if !end_of_options && positionals.len() == 1 && arg == "--" && args.get(i + 1).is_some() {
            return Err(format!("ambiguous `--` after agent id; for a literal `--` message put --subject before the id; otherwise omit `--`\n{USAGE}"));
        }
        if !end_of_options && positionals.len() != 1 {
            if arg == "--" {
                end_of_options = true;
                i += 1;
                continue;
            }
            if arg == "--subject" {
                if subject.is_some() {
                    return Err(format!("--subject was passed more than once\n{USAGE}"));
                }
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| format!("--subject needs a value\n{USAGE}"))?;
                if value.starts_with('-') {
                    return Err(format!("--subject needs a value; use --subject=<s> for values starting with `-`\n{USAGE}"));
                }
                subject = Some(value.clone());
                i += 2;
                continue;
            }
            if let Some(value) = arg.strip_prefix("--subject=") {
                if subject.is_some() {
                    return Err(format!("--subject was passed more than once\n{USAGE}"));
                }
                if value.is_empty() {
                    return Err(format!("--subject needs a value\n{USAGE}"));
                }
                subject = Some(value.to_string());
                i += 1;
                continue;
            }
            if arg.starts_with("--") && positionals.len() != 1 {
                return Err(format!("unknown flag `{arg}`\n{USAGE}"));
            }
        }
        positionals.push(arg.clone());
        i += 1;
    }
    match positionals.len() {
        0 | 1 => return Err(USAGE.into()),
        2 => {}
        _ => {
            return Err(format!(
                "too many arguments: expected <id> and <text>\n{USAGE}"
            ))
        }
    }
    let id = positionals.remove(0);
    let text = positionals.remove(0);
    if id.starts_with('-') {
        return Err(format!("agent id cannot start with `-`\n{USAGE}"));
    }
    if id.trim().is_empty() {
        return Err(format!("agent id is empty\n{USAGE}"));
    }
    if text.trim().is_empty() {
        return Err(format!("message text is empty\n{USAGE}"));
    }
    Ok((id, text, subject.unwrap_or_default()))
}

fn print_json(v: Value) -> Result<(), Box<dyn std::error::Error>> {
    println!("{}", serde_json::to_string_pretty(&v)?);
    Ok(())
}

fn pid_file() -> std::path::PathBuf {
    match env::var_os("LASTDB_APP_DATA") {
        Some(dir) => std::path::PathBuf::from(dir).join("lastcorp-serve.pid"),
        None => std::path::PathBuf::from(config_env::home_dir()).join(".lastdb/lastcorp-serve.pid"),
    }
}

// Keep the lock until process exit, including runtime shutdown. Never unlink it:
// another process could otherwise lock a different inode at the same path.
static SERVE_LOCK: std::sync::OnceLock<std::fs::File> = std::sync::OnceLock::new();

fn acquire_serve_lock(pid_file: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};

    let parent = pid_file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or("missing lock directory")?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(parent)?;
    let meta = dir.metadata()?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o022 != 0 {
        return Err("lastcorp serve lock directory must be owned by the current user and not writable by others".into());
    }
    let name = std::ffi::CString::new("lastcorp-serve.lock")?;
    // SAFETY: dir is open and name is a valid, NUL-terminated filename.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    use std::os::fd::FromRawFd;
    // SAFETY: openat returned a new, owned descriptor.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let held = file.metadata()?;
    if !held.is_file() || held.uid() != uid || held.nlink() != 1 || held.mode() & 0o022 != 0 {
        return Err(
            "lastcorp serve lock must be a private, singly linked file owned by the current user"
                .into(),
        );
    }
    // POSIX record locks identify their owner, even before it publishes a PID.
    // No other descriptor for this inode may be closed while this lock is held:
    // closing any such descriptor releases this process's record locks.
    let mut acquired = false;
    for _ in 0..8 {
        // SAFETY: zero is valid for flock's fields; the fields below specify
        // a write lock over the whole file, through the current end and beyond.
        let mut lock: libc::flock = unsafe { std::mem::zeroed() };
        lock.l_type = libc::F_WRLCK as _;
        lock.l_whence = libc::SEEK_SET as _;
        // SAFETY: file and the pointer to lock remain valid for this call.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) } == 0 {
            acquired = true;
            break;
        }
        let error = std::io::Error::last_os_error();
        if !matches!(
            error.raw_os_error(),
            Some(libc::EACCES) | Some(libc::EAGAIN)
        ) {
            return Err(error.into());
        }
        // The owner can exit between the failed acquisition and this query.
        // Retry acquisition if the kernel reports that the lock is now free.
        // SAFETY: file and the pointer to lock remain valid for this call.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut lock) } == -1 {
            return Err(std::io::Error::last_os_error().into());
        }
        if lock.l_type != libc::F_UNLCK as libc::c_short {
            if lock.l_pid > 0 {
                return Err(format!("lastcorp serve already runs as PID {}", lock.l_pid).into());
            }
            return Err("lastcorp serve lock owner could not be identified".into());
        }
    }
    if !acquired {
        return Err("lastcorp serve lock changed repeatedly; try again".into());
    }
    let path = std::fs::symlink_metadata(parent.join("lastcorp-serve.lock"))?;
    let parent_now = std::fs::symlink_metadata(parent)?;
    if !path.is_file()
        || held.dev() != path.dev()
        || held.ino() != path.ino()
        || !parent_now.is_dir()
        || meta.dev() != parent_now.dev()
        || meta.ino() != parent_now.ino()
    {
        return Err(
            "lastcorp serve lock or its directory changed; cannot establish ownership".into(),
        );
    }
    SERVE_LOCK
        .set(file)
        .map_err(|_| "lastcorp serve lock already held in this process")?;
    Ok(())
}

async fn serve(db: LastDbClient, args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{Read, Write};
    use std::os::unix::fs::OpenOptionsExt;

    let pid_file = pid_file();
    acquire_serve_lock(&pid_file)?;
    let legacy = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&pid_file);
    if let Some(file) = match legacy {
        Ok(file) => Some(file),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    } {
        if !file.metadata()?.is_file() {
            return Err("legacy lastcorp serve PID path is not a regular file".into());
        }
        let mut raw = String::new();
        file.take(64).read_to_string(&mut raw)?;
        if let Ok(old) = raw.trim().parse::<i32>() {
            // SAFETY: signal 0 only checks that the process exists.
            if old > 0 && old as u32 != std::process::id() && {
                let result = unsafe { libc::kill(old, 0) };
                result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
            } {
                eprintln!("error: lastcorp serve already runs as PID {old}");
                std::process::exit(1);
            }
        }
    }
    // Publish atomically without opening or truncating the existing PID path.
    // Leave the file in place on exit: the PID remains live through runtime
    // shutdown, and a stale PID is already handled by the legacy readers.
    let parent = pid_file.parent().ok_or("missing PID directory")?;
    let temporary = parent.join(format!(".lastcorp-serve.pid.{}", std::process::id()));
    let mut publication = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)?;
    let published = (|| -> std::io::Result<()> {
        writeln!(publication, "{}", std::process::id())?;
        std::fs::rename(&temporary, &pid_file)
    })();
    if published.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    published?;
    let port = flag(args, "--port")
        .or_else(|| env::var("LAST_CORP_PORT").ok())
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(3000);
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("error: cannot listen on http://{addr}: {e}");
            std::process::exit(1);
        }
    };
    // With `--port 0` the system picks the port.
    let port = listener.local_addr()?.port();
    // Legacy servers do not honor the lock; a quiescent handover is required.
    if db.has_own_database() {
        if let Err(e) = db.place_schemas().await {
            // The company works on with the schemas that are there; a new one comes later.
            eprintln!(
                "the app's schemas are not in the company's database yet: {}",
                e.message
            );
            let db = db.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    if db.place_schemas().await.is_ok() {
                        break;
                    }
                }
            });
        }
    }
    // Before an agent works: afterwards the boards have one place.
    if let Err(e) = board_store::settle(&db).await {
        eprintln!(
            "lastcorp: the move of the boards is not finished; the next start goes on: {}: {}",
            e.code, e.message
        );
    }
    let router = Arc::new(router::AgentRouter::new(db.clone()));
    router.bootstrap().await?;
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    install_shutdown_signals(&shutdown_tx)?;
    let runtime = shifts::Runtime::start(db.clone(), router, shutdown_rx.clone()).await?;
    log_prune::spawn(db.clone());
    spawn_rollover_watchdog(db.socket_path(), shutdown_tx.clone());
    println!("LastCorp is live at http://127.0.0.1:{port}");
    let page = web::build_router(runtime.clone(), port);
    let serve_result = serve_http(listener, page, shutdown_rx.clone()).await;
    let _ = shutdown_tx.send(true);
    runtime.shutdown().await;
    serve_result?;
    Ok(())
}

pub(crate) async fn wait_for_shutdown(mut shutdown: tokio::sync::watch::Receiver<bool>) {
    loop {
        if *shutdown.borrow() {
            return;
        }
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(unix)]
fn install_shutdown_signals(shutdown: &tokio::sync::watch::Sender<bool>) -> std::io::Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigterm = signal(SignalKind::terminate())?;
    let shutdown = shutdown.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = sigint.recv() => {}
            _ = sigterm.recv() => {}
        }
        let _ = shutdown.send(true);
    });
    Ok(())
}

#[cfg(not(unix))]
fn install_shutdown_signals(shutdown: &tokio::sync::watch::Sender<bool>) -> std::io::Result<()> {
    let shutdown = shutdown.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = shutdown.send(true);
        }
    });
    Ok(())
}

#[cfg(target_os = "macos")]
async fn serve_http(
    listener: tokio::net::TcpListener,
    page: axum::Router,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()> {
    interactive::serve(listener, page, shutdown).await
}

#[cfg(not(target_os = "macos"))]
async fn serve_http(
    listener: tokio::net::TcpListener,
    page: axum::Router,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()> {
    let graceful = shutdown.clone();
    let mut server = tokio::spawn(async move {
        axum::serve(listener, page)
            .with_graceful_shutdown(wait_for_shutdown(graceful))
            .await
    });
    tokio::select! {
        result = &mut server => return result?,
        _ = wait_for_shutdown(shutdown) => {}
    }
    match tokio::time::timeout(Duration::from_millis(750), &mut server).await {
        Ok(result) => result?,
        Err(_) => {
            server.abort();
            Ok(())
        }
    }
}

/// Exit when the LastDB socket goes away or (under a supervisor) a new release is installed,
/// so the supervisor starts the right binary. Agents resume from their records.
fn spawn_rollover_watchdog(socket_path: String, shutdown: tokio::sync::watch::Sender<bool>) {
    let supervised = supervised();
    let boot_source = provider_host::startup_executable()
        .ok()
        .and_then(|p| p.parent().and_then(|d| d.parent()).map(|s| s.to_path_buf()));
    let current = config_env::lastdb_apps_root()
        .join("lastcorp")
        .join("current")
        .join("source");
    tokio::spawn(async move {
        let mut missing = 0u8;
        let mut moved = 0u8;
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            if !socket_path.is_empty() && !std::path::Path::new(&socket_path).exists() {
                missing += 1;
                if missing >= 2 {
                    eprintln!("lastcorp serve: the LastDB socket {socket_path} is gone; exiting");
                    let _ = shutdown.send(true);
                    break;
                }
            } else {
                missing = 0;
            }
            if supervised {
                if let (Some(boot), Ok(now)) = (&boot_source, std::fs::canonicalize(&current)) {
                    if &now != boot {
                        moved += 1;
                        if moved >= 3 {
                            eprintln!(
                                "lastcorp serve: a new release is installed at {}; exiting",
                                now.display()
                            );
                            let _ = shutdown.send(true);
                            break;
                        }
                        continue;
                    }
                }
            }
            moved = 0;
        }
    });
}
