mod agent_role;
mod ask;
mod company;
mod config_env;
mod deps;
mod files;
mod github;
mod lastdb;
mod live;
mod news;
mod open;
mod process_identity;
mod provider_host;
mod provider_outcome;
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

const HELP: &str = "lastcorp: a company of agents on LastDB.

  lastcorp serve [--port 3000]       run the company and the owner's page
  lastcorp open                      show the Mac app (the first time, fetch it)
  lastcorp files [--port 3001]       view this database's files without running agents
  lastcorp publish-file <name>       save a deliverable from standard input
  lastcorp agents                    everyone in the company
  lastcorp inspect <id>              one agent, with its notes and mail
  lastcorp send <id> <text> [--subject <s>]
                                     write to an agent (the CEO is `ceo`)
  lastcorp mail [--limit N]          the owner's inbox
  lastcorp stop <id>                 stop an agent and everyone under it
  lastcorp charter [--set <file>]    read or replace the company charter
  lastcorp router [status|probe]     the model provider
  lastcorp tool-mcp                  scoped company tools over stdio
  lastcorp tool <op>                 an agent's tool call (inside a turn only)
  lastcorp provider-host ...         the native helper that runs model turns
  lastcorp schemas | --version";

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        // One readable line, not a debug dump: `lastcorp: <code>: <message>`.
        match e.downcast_ref::<LastDbError>() {
            Some(e) => eprintln!("lastcorp: {}: {}", e.code, e.message),
            None => eprintln!("lastcorp: {e}"),
        }
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    provider_host::initialize_process_identity().map_err(std::io::Error::other)?;
    let args: Vec<String> = env::args().skip(1).collect();
    let subcmd = args.first().map(|s| s.as_str()).unwrap_or("serve");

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
            | "mail"
            | "stop"
            | "charter"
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
            let agents = company::list_agents(&db).await?;
            println!("{:<28} {:<9} {:<20} SUMMARY", "AGENT", "STATE", "PARENT");
            for a in agents {
                let summary: String = a.summary.replace('\n', " ").chars().take(70).collect();
                println!(
                    "{:<28} {:<9} {:<20} {}",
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
            let id = args
                .get(1)
                .ok_or("usage: lastcorp send <id> <text> [--subject <s>]")?;
            let text = args
                .get(2)
                .ok_or("usage: lastcorp send <id> <text> [--subject <s>]")?;
            let subject = flag(&args, "--subject").unwrap_or_default();
            let (agent, _) = company::read_agent(&db, id).await?.ok_or("no such agent")?;
            if agent.state == company::LEFT {
                company::update_agent(&db, id, |a| {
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
            let m = company::send(&db, company::OWNER, id, "message", &subject, text).await?;
            print_json(json!({"sent": m, "to": id}))
        }
        "mail" => {
            let n = flag(&args, "--limit")
                .and_then(|v| v.parse().ok())
                .unwrap_or(20);
            print_json(json!({"mail": company::recent_mail(&db, company::OWNER, n).await?}))
        }
        "stop" => {
            let id = args.get(1).ok_or("usage: lastcorp stop <id>")?;
            print_json(json!({"stopped": company::stop_tree(&db, id, company::OWNER).await?}))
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
        "router" => {
            let router = router::AgentRouter::new(db.clone());
            match args.get(1).map(String::as_str).unwrap_or("status") {
                "probe" => print_json(json!({"probes": router.probe_all().await?})),
                _ => print_json(json!({"providers": router.list_providers_detailed().await?,
                    "operational": serde_json::to_value(router.operational_readiness().await?)?})),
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

async fn serve(db: LastDbClient, args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let pid_file = pid_file();
    if let Ok(raw) = std::fs::read_to_string(&pid_file) {
        if let Ok(old) = raw.trim().parse::<i32>() {
            // SAFETY: signal 0 only checks that the process exists.
            if old as u32 != std::process::id() && unsafe { libc::kill(old, 0) } == 0 {
                eprintln!("error: lastcorp serve already runs as PID {old}");
                std::process::exit(1);
            }
        }
    }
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
    let _ = std::fs::write(&pid_file, format!("{}\n", std::process::id()));
    let router = Arc::new(router::AgentRouter::new(db.clone()));
    router.bootstrap().await?;
    let runtime = shifts::Runtime::start(db.clone(), router).await?;
    spawn_rollover_watchdog(db.socket_path(), pid_file);
    println!("LastCorp is live at http://127.0.0.1:{port}");
    axum::serve(listener, web::build_router(runtime, port)).await?;
    Ok(())
}

/// Exit when the LastDB socket goes away or (under a supervisor) a new release is installed,
/// so the supervisor starts the right binary. Agents resume from their records.
fn spawn_rollover_watchdog(socket_path: String, pid_file: std::path::PathBuf) {
    let supervised = env::var("LAST_CORP_SUPERVISED").ok().as_deref() == Some("1");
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
                    let _ = std::fs::remove_file(&pid_file);
                    std::process::exit(0);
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
                            let _ = std::fs::remove_file(&pid_file);
                            std::process::exit(0);
                        }
                        continue;
                    }
                }
            }
            moved = 0;
        }
    });
}
