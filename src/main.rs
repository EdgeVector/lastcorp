mod agent_actions;
mod agent_context;
mod agent_intake;
mod agent_owner;
mod agent_rename;
mod agent_role;
mod agent_runtime;
mod agent_tools;
mod app_currency;
mod app_skills;
mod arena;
mod autonomy;
mod change_watch;
mod company;
mod config_env;
mod cross_repo_audit;
mod decision_deck;
mod dogfood;
mod ecosystem_dogfood;
mod failure_intake;
mod github_budget;
mod human_gates;
mod incident_cluster;
mod kpi_targets;
mod lastdb;
mod launch_pipeline;
mod north_star;
mod papercut_groomer;
mod pr_shepherd;
mod probes;
mod project;
mod provider_host;
mod provider_outcome;
mod qualification_runner;
mod read_gate;
mod registry_catalog;
mod repo_preflight;
mod reroute;
mod review_actions;
mod rollout_chains;
mod router;
mod schedules;
mod schemas;
mod shipped;
mod spectator;
mod time_util;
mod tool_mcp;
mod verify_and_map;
mod war_room;
mod web;
mod work_index;
mod work_ownership;
mod worker;

use company::{default_guardian_spec_for_domain, CompanySupervisor, NewWorkRequest};
use lastdb::LastDbClient;
use schemas::*;
use std::collections::BTreeMap;
use std::env;
use std::net::SocketAddr;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    provider_host::initialize_process_identity().map_err(std::io::Error::other)?;
    let args: Vec<String> = env::args().skip(1).collect();
    let subcmd = args.first().map(|s| s.as_str()).unwrap_or("serve");

    if matches!(subcmd, "-V" | "--version" | "version") {
        println!("lastcorp {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if subcmd == "schemas" {
        println!("{}", serde_json::to_string_pretty(&schemas::all())?);
        return Ok(());
    }
    if command_help_requested(&args) {
        print_command_help(subcmd);
        return Ok(());
    }
    // The provider host has no database access. It must start outside the app's
    // Seatbelt so it can give each model's tools their own narrower OS profile.
    if subcmd == "provider-host" {
        println!(
            "{}",
            serde_json::to_string_pretty(&provider_host::command(&args[1..]).await?)?
        );
        return Ok(());
    }
    // Agent tools are a client of the running coordinator. They never bootstrap
    // another supervisor or inherit direct LastDB execution-record access.
    if subcmd == "tool-mcp" {
        if args.len() != 1 {
            return Err("usage: lastcorp tool-mcp".into());
        }
        tool_mcp::serve().await?;
        return Ok(());
    }
    if subcmd == "tool" {
        let result = agent_runtime::tool_client(&args[1..]).await?;
        if result.get("ok").and_then(serde_json::Value::as_bool) == Some(false) {
            return Err(result
                .get("error")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("management tool refused the request")
                .into());
        }
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(());
    }

    let db = LastDbClient::from_env();
    let sup = CompanySupervisor::new(db.clone());

    match subcmd {
        "intake" => {
            let result = agent_intake::command(&db, &args[1..]).await?;
            println!("{}", serde_json::to_string_pretty(&result)?);
            Ok(())
        }
        "agent" => {
            let result = agent_runtime::command(sup, &args[1..]).await?;
            println!("{}", serde_json::to_string_pretty(&result)?);
            Ok(())
        }
        "-h" | "--help" | "help" => {
            print_help();
            Ok(())
        }
        "serve" => {
            let home = config_env::home_dir();
            let pid_file = format!("{}/.lastdb/lastcorp-serve.pid", home);
            if let Ok(raw_pid) = std::fs::read_to_string(&pid_file) {
                if let Ok(old_pid) = raw_pid.trim().parse::<u32>() {
                    if old_pid != std::process::id() {
                        let alive = std::process::Command::new("/bin/kill")
                            .args(["-0", &old_pid.to_string()])
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .status()
                            .map(|s| s.success())
                            .unwrap_or(false);
                        if alive {
                            eprintln!(
                                "error: another last-corp serve daemon (PID {}) is already running; refusing duplicate launch",
                                old_pid
                            );
                            std::process::exit(1);
                        }
                    }
                }
            }

            let port = parse_flag(&args, "--port")
                .or_else(|| env::var("LAST_CORP_PORT").ok())
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(3000);

            // Bind TCP port BEFORE starting background loops so duplicate launches exit cleanly instead of leaving orphans.
            let addr = SocketAddr::from(([127, 0, 0, 1], port));
            let listener = match tokio::net::TcpListener::bind(addr).await {
                Ok(l) => l,
                Err(e) => {
                    eprintln!(
                        "error: failed to bind Last Corporation Command Center on http://{}: {}",
                        addr, e
                    );
                    std::process::exit(1);
                }
            };
            let _ = std::fs::write(&pid_file, format!("{}\n", std::process::id()));

            println!(
                "Bootstrapping LastCorporation schemas & roster on {} ...",
                db.socket_path()
            );
            sup.bootstrap().await?;
            worker::recover_interrupted_worktree_coding_runs(&db).await;
            sup.start_all_loops().await?;
            // Start agents added or renamed from the CLI while serve runs; retired loops stop
            // themselves when their registry record is gone.
            let roster = sup.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    let _ = roster.start_all_loops().await;
                }
            });
            spawn_serve_rollover_watchdog(db.socket_path().to_string(), pid_file.clone());
            println!("The Last Corporation is live at http://{}", addr);

            let router = web::build_router(sup);
            axum::serve(listener, router).await?;
            Ok(())
        }
        "status" => {
            sup.bootstrap().await?;
            let agents = db.read_all_in_schema(SCHEMA_AGENT_STATE).await?;
            let work = work_index::open_items(&db).await?;
            let changes = db.changes(0, Some(ALL_CORP_SCHEMAS), 0).await?;
            let cfg = db.read_one(SCHEMA_COMPANY_CONFIG, "settings", None).await?;

            let mut work_statuses = BTreeMap::<String, usize>::new();
            for item in &work {
                let status = item
                    .record
                    .get("work_status")
                    .and_then(|v| v.as_str())
                    .filter(|status| !status.is_empty())
                    .unwrap_or("unknown");
                *work_statuses.entry(status.to_string()).or_default() += 1;
            }
            let workload_breakdown = work_statuses
                .iter()
                .map(|(status, count)| format!("{status}: {count}"))
                .collect::<Vec<_>>()
                .join(", ");

            println!("The Last Corporation — Status");
            println!("  LastDB socket : {}", db.socket_path());
            println!("  Change seq    : #{}", changes.head);
            println!(
                "  Credit mode   : {}",
                cfg.and_then(|c| c
                    .record
                    .get("credit_mode")
                    .and_then(|v| v.as_str())
                    .map(String::from))
                    .unwrap_or_else(|| "lean".to_string())
            );
            println!("  Agents        : {}", agents.len());
            println!("  Open work     : {} ({workload_breakdown})", work.len());
            Ok(())
        }
        "agents" => {
            sup.bootstrap().await?;
            let states = db.read_all_in_schema(SCHEMA_AGENT_STATE).await?;
            println!(
                "{:<22} {:<10} {:<10} {:<8} {}",
                "AGENT", "TIER", "SIGNAL", "CYCLES", "CURRENT FOCUS"
            );
            for s in states {
                let id = s
                    .record
                    .get("agent_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let tier = s.record.get("tier").and_then(|v| v.as_str()).unwrap_or("");
                let sig = s
                    .record
                    .get("health_signal")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let cyc = s
                    .record
                    .get("cycle_count")
                    .and_then(|v| v.as_str())
                    .unwrap_or("0");
                let foc = s
                    .record
                    .get("current_focus")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                println!("{:<22} {:<10} {:<10} {:<8} {}", id, tier, sig, cyc, foc);
            }
            Ok(())
        }
        "inspect" => {
            let Some(agent_id) = args.get(1) else {
                eprintln!("usage: last-corp inspect <AGENT_ID>");
                std::process::exit(2);
            };
            sup.bootstrap().await?;
            let Some(st) = db.read_one(SCHEMA_AGENT_STATE, agent_id, None).await? else {
                eprintln!("error: agent '{}' not found", agent_id);
                std::process::exit(1);
            };
            let docs = db
                .read_range(SCHEMA_AGENT_DOC, agent_id, None, None, 20)
                .await?;
            let ledger = db
                .read_range(SCHEMA_ACTION_LEDGER, agent_id, None, Some("actor_id"), 15)
                .await?;

            println!(
                "=== {} ({}) ===",
                agent_id,
                st.record
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
            );
            println!(
                "Mission : {}",
                st.record
                    .get("mission")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
            );
            println!(
                "Focus   : {}",
                st.record
                    .get("current_focus")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
            );
            println!(
                "Signal  : {} — {}",
                st.record
                    .get("health_signal")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
                st.record
                    .get("last_signal_summary")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
            );
            println!("\n--- Documents ({}) ---", docs.len());
            for d in docs {
                println!(
                    "[{}] {} (updated {})",
                    d.record
                        .get("doc_slug")
                        .and_then(|v| v.as_str())
                        .unwrap_or(""),
                    d.record.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                    d.record
                        .get("updated_at")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                );
            }
            println!("\n--- Recent Ledger Entries ({}) ---", ledger.len());
            for l in ledger.into_iter().take(10) {
                println!(
                    "  {}  {:<20} {}",
                    l.record
                        .get("created_at")
                        .and_then(|v| v.as_str())
                        .unwrap_or(""),
                    l.record
                        .get("action_type")
                        .and_then(|v| v.as_str())
                        .unwrap_or(""),
                    l.record
                        .get("summary")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                );
            }
            Ok(())
        }
        "project" => {
            use project::ProjectAction;
            if args.iter().any(|arg| arg == "--runtime") {
                let action = args.get(1).map(String::as_str).unwrap_or("");
                if !matches!(action, "launch" | "resume") {
                    return Err("--runtime supports project launch or resume".into());
                }
                let key = args.get(2).ok_or("a project key is required")?;
                let workspace = parse_flag(&args, "--workspace")
                    .ok_or("--workspace is required for an owned isolated workspace")?;
                let id = parse_flag(&args, "--agent")
                    .ok_or("--agent is required for the project lead")?;
                let brief = args
                    .get(3)
                    .filter(|s| !s.starts_with("--"))
                    .map(String::as_str)
                    .unwrap_or("");
                let result = project::run_runtime(
                    &sup,
                    if action == "launch" {
                        ProjectAction::Launch
                    } else {
                        ProjectAction::Resume
                    },
                    key,
                    brief,
                    std::path::Path::new(&workspace),
                    &id,
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&result)?);
                return Ok(());
            }
            let result = match &args[1..] {
                [] => project::list().await?,
                [action] if action == "list" => project::list().await?,
                [action, key] if action == "show" => project::show(&sup, key).await?,
                [action, key, other, detail] if action == "conflict" => {
                    project::escalate(&sup, key, other, detail).await?
                }
                [action, key, brief @ ..]
                    if matches!(action.as_str(), "launch" | "resume" | "resolve") && brief.len() <= 1 =>
                {
                    let action = match action.as_str() {
                        "launch" => ProjectAction::Launch,
                        "resume" => ProjectAction::Resume,
                        _ => ProjectAction::Resolve,
                    };
                    project::run(&sup, action, key, brief.first().map_or("", String::as_str)).await?
                }
                _ => return Err("Usage: lastcorp project list | show <project> | launch <project> [brief] | resume <project> [brief] | conflict <project> <other> <detail> | resolve <project> [brief]".into()),
            };
            println!("{}", serde_json::to_string_pretty(&result)?);
            Ok(())
        }
        "ask" | "chat" => {
            if args.len() < 3 {
                eprintln!("usage: last-corp ask <AGENT_ID> \"<MESSAGE>\" [--llm]");
                std::process::exit(2);
            }
            let agent_id = &args[1];
            let use_llm = args.iter().any(|a| a == "--llm");
            let msg_parts: Vec<&str> = args[2..]
                .iter()
                .filter(|a| a.as_str() != "--llm")
                .map(|s| s.as_str())
                .collect();
            let message = msg_parts.join(" ");

            sup.bootstrap().await?;
            let reply = sup.talk_to_agent(agent_id, &message, use_llm).await?;
            println!(
                "{}",
                reply.get("reply").and_then(|v| v.as_str()).unwrap_or("")
            );
            Ok(())
        }
        "hire" => {
            let Some(domain) = parse_flag(&args, "--domain").or_else(|| args.get(1).cloned())
            else {
                eprintln!("usage: last-corp hire --domain <REPO_OR_DOMAIN> [--id <AGENT_ID>] [--title <TITLE>]");
                std::process::exit(2);
            };
            sup.bootstrap().await?;
            let mut spec = default_guardian_spec_for_domain(&domain);
            if let Some(id) = parse_flag(&args, "--id") {
                spec.agent_id = id;
            }
            if let Some(title) = parse_flag(&args, "--title") {
                spec.title = title;
            }
            let out = sup.hire_agent(spec, "FOUNDER").await?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        "propose" => {
            let Some(title) = parse_flag(&args, "--title") else {
                eprintln!("usage: lastcorp propose --title \"...\" --domain \"owner/repo\" --signal \"...\" [--summary \"...\"]");
                std::process::exit(2);
            };
            let domain = parse_flag(&args, "--domain").unwrap_or_else(|| "lastcorp".to_string());
            let signal = parse_flag(&args, "--signal").unwrap_or_default();
            let summary = parse_flag(&args, "--summary").unwrap_or_else(|| title.clone());

            sup.bootstrap().await?;
            let out = sup
                .create_work_item(NewWorkRequest {
                    title,
                    work_kind: "feature".to_string(),
                    domain,
                    summary,
                    validation_signal: signal,
                    requested_by: "FOUNDER".to_string(),
                    owner_agent: None,
                    auto_execute: false,
                })
                .await?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        "execute" => {
            let Some(item_id) = args.get(1) else {
                eprintln!("usage: last-corp execute <WORK_ITEM_ID>");
                std::process::exit(2);
            };
            sup.bootstrap().await?;
            let result = agent_intake::dispatch(&db, item_id).await?;
            println!("{}", serde_json::to_string_pretty(&result)?);
            Ok(())
        }
        "digest" => {
            sup.bootstrap().await?;
            let force = args.iter().any(|a| a == "--compile");
            let rec = if force {
                sup.compile_daily_digest("FOUNDER").await?
            } else if let Some(existing) = db.read_one(SCHEMA_DAILY_DIGEST, "LATEST", None).await? {
                existing.record
            } else {
                sup.compile_daily_digest("COO").await?
            };
            println!(
                "{}",
                rec.get("body_markdown")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
            );
            Ok(())
        }
        "ledger" => {
            sup.bootstrap().await?;
            let actor = parse_flag(&args, "--actor");
            let limit = parse_flag(&args, "--limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(25);
            let rows = if let Some(a) = actor {
                db.read_range(SCHEMA_ACTION_LEDGER, &a, None, Some("actor_id"), limit)
                    .await?
            } else {
                db.read_range(SCHEMA_ACTION_LEDGER, "GLOBAL", None, None, limit)
                    .await?
            };
            for r in rows {
                println!(
                    "{}  {:<18} {:<20} [{}] {}",
                    r.record
                        .get("created_at")
                        .and_then(|v| v.as_str())
                        .unwrap_or(""),
                    r.record
                        .get("actor_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or(""),
                    r.record
                        .get("action_type")
                        .and_then(|v| v.as_str())
                        .unwrap_or(""),
                    r.record
                        .get("verdict")
                        .and_then(|v| v.as_str())
                        .unwrap_or(""),
                    r.record
                        .get("summary")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                );
            }
            Ok(())
        }
        "router" => {
            sup.bootstrap().await?;
            let action = args.get(1).map(|s| s.as_str()).unwrap_or("status");
            match action {
                "status" => {
                    let providers = sup.router.list_providers_detailed().await?;
                    println!(
                        "{:<5} {:<10} {:<14} {:<8} {:<10} {:<24} {:<8} {}",
                        "RANK",
                        "PROVIDER",
                        "CREDITS",
                        "ENABLED",
                        "FALLBACK",
                        "NORMAL MODEL",
                        "CALLS",
                        "NOTE"
                    );
                    for p in providers {
                        println!(
                            "#{:<4} {:<10} {:<14} {:<8} {:<10} {:<24} {:<8} {}",
                            p.get("priority_rank")
                                .and_then(|v| v.as_str())
                                .unwrap_or(""),
                            p.get("provider_id").and_then(|v| v.as_str()).unwrap_or(""),
                            p.get("credit_status")
                                .and_then(|v| v.as_str())
                                .unwrap_or(""),
                            p.get("enabled").and_then(|v| v.as_str()).unwrap_or(""),
                            if p.get("fallback_ready").and_then(|v| v.as_bool()) == Some(true) {
                                "ready"
                            } else {
                                "none"
                            },
                            model_label(&p, "normal_model"),
                            format!(
                                "{}/{}",
                                p.get("success_calls")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("0"),
                                p.get("total_calls").and_then(|v| v.as_str()).unwrap_or("0")
                            ),
                            p.get("remaining_note")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                        );
                    }
                }
                "probe" => {
                    let target = args.get(2).map(|s| s.as_str()).unwrap_or("all");
                    if target == "all" {
                        println!("Probing live credit availability across all enabled LLM CLIs...");
                        let providers = sup.router.probe_all().await?;
                        for p in providers {
                            println!(
                                "#{:<2} {:<8} -> {:<14} ({}ms) {}",
                                p.get("priority_rank")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or(""),
                                p.get("provider_id").and_then(|v| v.as_str()).unwrap_or(""),
                                p.get("credit_status")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or(""),
                                p.get("last_latency_ms")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("0"),
                                p.get("remaining_note")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                            );
                        }
                    } else {
                        let p = sup.router.probe_provider(target).await?;
                        println!("{}", serde_json::to_string_pretty(&p)?);
                    }
                }
                "order" => {
                    let Some(csv) = args.get(2) else {
                        eprintln!("usage: last-corp router order codex,claude,agy,grok");
                        std::process::exit(2);
                    };
                    let order: Vec<String> = csv.split(',').map(|s| s.trim().to_string()).collect();
                    let providers = sup.router.reorder(&order).await?;
                    let names: Vec<&str> = providers
                        .iter()
                        .filter_map(|p| p.get("provider_id").and_then(|v| v.as_str()))
                        .collect();
                    println!("Updated sequence: {}", names.join(" -> "));
                }
                "models" => {
                    let only = args.get(2).map(|s| s.as_str());
                    let providers = sup.router.list_providers_detailed().await?;
                    for p in providers {
                        let id = p.get("provider_id").and_then(|v| v.as_str()).unwrap_or("");
                        if only.is_some_and(|o| o != id) {
                            continue;
                        }
                        println!("{}", id);
                        for tier in ["fast", "normal", "hard"] {
                            println!(
                                "  {:<7} {}",
                                tier,
                                model_label(&p, &format!("{}_model", tier))
                            );
                        }
                        if id == "codex" {
                            let catalog = router::codex_catalog().await;
                            if catalog.is_empty() {
                                println!(
                                    "  available: unknown (could not run `codex debug models`)"
                                );
                            } else {
                                let listed: Vec<&str> = catalog
                                    .iter()
                                    .filter(|m| router::codex_model_selectable(m))
                                    .map(|m| m.slug.as_str())
                                    .collect();
                                println!("  available: {}", listed.join(", "));
                            }
                        }
                    }
                }
                "model" => {
                    let usage = "usage: lastcorp router model <provider> <fast|normal|hard|all> <MODEL|auto>\n  auto = use the newest model the provider offers (see `lastcorp router models`)";
                    if args.len() < 5 {
                        eprintln!("{}", usage);
                        std::process::exit(2);
                    }
                    let (provider, tier, choice) =
                        (args[2].as_str(), args[3].as_str(), args[4].trim());
                    if choice.is_empty() || !["fast", "normal", "hard", "all"].contains(&tier) {
                        eprintln!("{}", usage);
                        std::process::exit(2);
                    }
                    if provider == "codex" && !router::is_auto_model_choice(choice) {
                        let catalog = router::codex_catalog().await;
                        if !catalog.is_empty() && !catalog.iter().any(|m| m.slug == choice) {
                            eprintln!(
                                "codex does not offer `{}`. Available: {}",
                                choice,
                                catalog
                                    .iter()
                                    .filter(|m| router::codex_model_selectable(m))
                                    .map(|m| m.slug.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            );
                            std::process::exit(2);
                        }
                    }
                    let pick = |t: &str| (tier == "all" || tier == t).then(|| choice.to_string());
                    sup.router
                        .update_provider(
                            provider,
                            "update_models",
                            None,
                            pick("fast"),
                            pick("normal"),
                            pick("hard"),
                        )
                        .await?;
                    let providers = sup.router.list_providers_detailed().await?;
                    if let Some(p) = providers
                        .iter()
                        .find(|p| p.get("provider_id").and_then(|v| v.as_str()) == Some(provider))
                    {
                        for t in ["fast", "normal", "hard"] {
                            println!("{:<7} {}", t, model_label(p, &format!("{}_model", t)));
                        }
                    }
                }
                "mark" => {
                    if args.len() < 4 {
                        eprintln!("usage: last-corp router mark <codex|claude|agy|grok> <mark_has_credits|mark_exhausted|enable|disable>");
                        std::process::exit(2);
                    };
                    let updated = sup
                        .router
                        .update_provider(&args[2], &args[3], None, None, None, None)
                        .await?;
                    println!("{}", serde_json::to_string_pretty(&updated)?);
                }
                "run" => {
                    let Some(prompt) = args.get(2) else {
                        eprintln!(
                            "usage: last-corp router run \"<PROMPT>\" [--tier fast|normal|hard]"
                        );
                        std::process::exit(2);
                    };
                    let tier = parse_flag(&args, "--tier").unwrap_or_else(|| "normal".to_string());
                    let prompt = format!("{prompt}{}", app_skills::context(prompt).await);
                    let res = sup.router.dispatch("CLI", &tier, &prompt, 55_000).await?;
                    println!(
                        "[{}/{} · {} · {}ms]\n{}",
                        res.selected_provider,
                        res.selected_model,
                        res.outcome,
                        res.latency_ms,
                        res.reply
                    );
                }
                _ => {
                    eprintln!(
                        "unknown router subcommand '{}'. Use status|probe|order|mark|run",
                        action
                    );
                    std::process::exit(2);
                }
            }
            Ok(())
        }
        "autonomy" => {
            let action = args.get(1).map(|s| s.as_str()).unwrap_or("status");
            if action == "upgrade-apps" {
                let dry_run = args.iter().any(|a| a == "--dry-run");
                if !dry_run {
                    let _ = sup.bootstrap().await;
                }
                let report =
                    app_currency::run_installed_app_currency_pass(&sup, true, dry_run).await;
                println!("{}", serde_json::to_string_pretty(&report)?);
                return Ok(());
            }
            sup.bootstrap().await?;
            match action {
                "status" => {
                    let st = autonomy::read_autonomy_state(&db).await;
                    println!("{}", serde_json::to_string_pretty(&st)?);
                }
                "cap" => {
                    let Some(n) = args.get(2).and_then(|s| s.parse::<u32>().ok()) else {
                        eprintln!("usage: last-corp autonomy cap <DAILY_LLM_CALLS>");
                        std::process::exit(2);
                    };
                    let st = autonomy::update_autonomy_state(
                        &sup,
                        autonomy::AutonomyUpdateReq {
                            daily_llm_cap: Some(n),
                            ..Default::default()
                        },
                    )
                    .await?;
                    println!("{}", serde_json::to_string_pretty(&st)?);
                }
                "reset" => {
                    let st = autonomy::update_autonomy_state(
                        &sup,
                        autonomy::AutonomyUpdateReq {
                            reset_today: Some(true),
                            ..Default::default()
                        },
                    )
                    .await?;
                    println!("{}", serde_json::to_string_pretty(&st)?);
                }
                "enable" | "disable" => {
                    let st = autonomy::update_autonomy_state(
                        &sup,
                        autonomy::AutonomyUpdateReq {
                            autonomy_enabled: Some(action == "enable"),
                            ..Default::default()
                        },
                    )
                    .await?;
                    println!("{}", serde_json::to_string_pretty(&st)?);
                }
                "auto-dispatch" => {
                    let on = matches!(args.get(2).map(|s| s.as_str()), Some("on" | "true" | "1"));
                    let st = autonomy::update_autonomy_state(
                        &sup,
                        autonomy::AutonomyUpdateReq {
                            auto_dispatch_workers: Some(on),
                            ..Default::default()
                        },
                    )
                    .await?;
                    println!("{}", serde_json::to_string_pretty(&st)?);
                }
                "reconcile" => {
                    let mut resolved =
                        human_gates::reconcile_human_gates_and_recovered_workflows(&sup, true)
                            .await;
                    let more = autonomy::reconcile_papercut_work_items(&sup).await;
                    for id in more {
                        if !resolved.contains(&id) {
                            resolved.push(id);
                        }
                    }
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "reconciled_count": resolved.len(),
                            "reconciled_items": resolved,
                        }))?
                    );
                }
                "groom" => {
                    let report = papercut_groomer::run_papercut_backlog_groomer(&sup, true).await;
                    println!("{}", serde_json::to_string_pretty(&report)?);
                }
                "tick" => {
                    println!(
                        "Running 1 bounded autonomous pass (papercut intake + open PR review)..."
                    );
                    let res = autonomy::run_manual_autonomy_pass(&sup).await?;
                    println!("{}", serde_json::to_string_pretty(&res)?);
                }
                "self-improve" => {
                    println!(
                        "Triggering CEO -> LastCorpGuardian Recursive Self-Improvement cycle..."
                    );
                    match autonomy::run_ceo_recursive_self_improvement(&sup, true).await? {
                        Some(w) => println!("{}", serde_json::to_string_pretty(&w)?),
                        None => println!(
                            "Skipped: a last-corp self-improvement work item is already in flight."
                        ),
                    }
                }
                _ => {
                    eprintln!("unknown autonomy subcommand '{}'. Use status|cap|reset|enable|disable|auto-dispatch|reconcile|groom|upgrade-apps|tick|self-improve", action);
                    std::process::exit(2);
                }
            }
            Ok(())
        }
        "shipped" => {
            sup.bootstrap().await?;
            let limit = parse_flag(&args, "--limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(30);
            let kind_filter = parse_flag(&args, "--kind").unwrap_or_else(|| "all".to_string());
            let as_json = args.iter().any(|a| a == "--json");
            let watch = args.iter().any(|a| a == "--watch");

            let matches_kind = |d: &serde_json::Value| -> bool {
                let cat = d.get("category").and_then(|v| v.as_str()).unwrap_or("");
                let is_pc = d
                    .get("is_papercut")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                match kind_filter.as_str() {
                    "prs" | "external_pr" => cat == "external_pr",
                    "upgrades" | "self_upgrade" => cat == "self_upgrade",
                    "reviews" | "pr_review" => cat == "pr_review",
                    "papercuts" | "papercut" => cat == "papercut" || is_pc,
                    _ => true,
                }
            };

            let report = shipped::collect_shipped_report(&db).await?;
            if as_json && !watch {
                println!("{}", serde_json::to_string_pretty(&report)?);
                return Ok(());
            }

            let sum = &report["summary"];
            println!("The Last Corporation — Autonomous Delivery Log");
            println!(
                "  Self-Upgrades Merged : {} (latest: {} {})",
                sum["self_upgrades_merged"].as_u64().unwrap_or(0),
                sum["last_shipped_commit"].as_str().unwrap_or("-"),
                sum["last_shipped_title"].as_str().unwrap_or("")
            );
            println!(
                "  External GitHub PRs  : {} merged · {} open",
                sum["external_prs_merged"].as_u64().unwrap_or(0),
                sum["external_prs_open"].as_u64().unwrap_or(0)
            );
            println!(
                "  PR Revisions Audited : {} ({} detailed in feed)",
                sum["pr_revisions_audited"].as_u64().unwrap_or(0),
                sum["pr_reviews_in_feed"].as_u64().unwrap_or(0)
            );
            println!(
                "  P0/P1 Papercuts      : {} triaged & scoped",
                sum["papercuts_triaged"].as_u64().unwrap_or(0)
            );
            println!(
                "  Last 24h Deliveries  : {} items · {} LLM calls today (seq #{})\n",
                sum["deliveries_last_24h"].as_u64().unwrap_or(0),
                sum["calls_today"].as_u64().unwrap_or(0),
                report["changes_head"].as_u64().unwrap_or(0)
            );

            let mut seen_ids = std::collections::HashSet::new();
            if let Some(items) = report["deliveries"].as_array() {
                for d in items {
                    if let Some(id) = d.get("id").and_then(|v| v.as_str()) {
                        seen_ids.insert(id.to_string());
                    }
                }
                for d in items.iter().filter(|d| matches_kind(d)).take(limit) {
                    print_shipped_row(d);
                }
            }

            if watch {
                let mut last_head = report["changes_head"].as_u64().unwrap_or(0);
                let cloud_interval = std::time::Duration::from_secs(30);
                let mut next_cloud_check = tokio::time::Instant::now() + cloud_interval;
                println!(
                    "\n--- Watching live completions over {} (seq #{}, Ctrl-C to exit) ---",
                    db.socket_path(),
                    last_head
                );
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    let Ok(ch) = db.changes(last_head, Some(ALL_CORP_SCHEMAS), 0).await else {
                        continue;
                    };
                    if ch.head > last_head {
                        last_head = ch.head;
                        next_cloud_check = tokio::time::Instant::now() + cloud_interval;
                        if let Ok(fresh) = shipped::collect_shipped_report(&db).await {
                            if let Some(items) = fresh["deliveries"].as_array() {
                                let mut new_items: Vec<&serde_json::Value> = items
                                    .iter()
                                    .filter(|d| {
                                        let id = d.get("id").and_then(|v| v.as_str()).unwrap_or("");
                                        !id.is_empty() && !seen_ids.contains(id)
                                    })
                                    .collect();
                                new_items.reverse();
                                for d in new_items {
                                    if let Some(id) = d.get("id").and_then(|v| v.as_str()) {
                                        seen_ids.insert(id.to_string());
                                    }
                                    if matches_kind(d) {
                                        print!("[LIVE seq #{}] ", last_head);
                                        print_shipped_row(d);
                                    }
                                }
                            }
                        }
                    } else if tokio::time::Instant::now() >= next_cloud_check {
                        next_cloud_check = tokio::time::Instant::now() + cloud_interval;
                        // A local record read wakes cloud sync. The next feed poll sees the update.
                        let _ = work_index::done_items(&db, Some(1)).await;
                    }
                }
            }
            Ok(())
        }
        "loops" => {
            sup.bootstrap().await?;
            let sub = args.get(1).map(|s| s.as_str()).unwrap_or("list");
            if sub == "run" {
                let (Some(aid), Some(lid)) = (args.get(2), args.get(3)) else {
                    eprintln!("usage: lastcorp loops run <AGENT_ID> <LOOP_ID>");
                    std::process::exit(2);
                };
                let res = schedules::run_due_self_wakeups(&sup, aid, Some(lid)).await;
                println!("{}", serde_json::to_string_pretty(&res)?);
                return Ok(());
            }
            if sub == "cancel" || sub == "delete" {
                let (Some(aid), Some(lid)) = (args.get(2), args.get(3)) else {
                    eprintln!("usage: lastcorp loops cancel <AGENT_ID> <LOOP_ID>");
                    std::process::exit(2);
                };
                let left =
                    schedules::toggle_or_delete_agent_loop(&sup, aid, lid, true, "FOUNDER").await?;
                println!("{}", serde_json::to_string_pretty(&left)?);
                return Ok(());
            }

            let filter_agent = if sub == "list" || sub.starts_with("--") {
                None
            } else {
                Some(sub.to_string())
            };
            let agent_ids: Vec<String> = if let Some(aid) = filter_agent {
                vec![aid]
            } else {
                db.read_all_in_schema(SCHEMA_AGENT_STATE)
                    .await?
                    .into_iter()
                    .filter_map(|s| {
                        s.record
                            .get("agent_id")
                            .and_then(|v| v.as_str())
                            .map(String::from)
                    })
                    .collect()
            };

            let loops_by_agent = schedules::read_many_agent_loops(&db, &agent_ids).await;
            if args.iter().any(|a| a == "--json") {
                println!("{}", serde_json::to_string_pretty(&loops_by_agent)?);
                return Ok(());
            }

            let now_s = time_util::now_epoch_secs();
            let mut total = 0usize;
            for aid in &agent_ids {
                if let Some(list) = loops_by_agent.get(aid) {
                    for l in list {
                        total += 1;
                        let status = if l.enabled { "ENABLED" } else { "PAUSED" };
                        let next_str = if !l.enabled {
                            "paused".to_string()
                        } else if l.next_wake_epoch <= now_s {
                            "due now".to_string()
                        } else {
                            format!(
                                "in {}",
                                schedules::format_duration_compact(l.next_wake_epoch - now_s)
                            )
                        };
                        println!(
                            "{:<20} {:<20} [{} · {} {} · runs={} · {}]",
                            aid, l.loop_id, status, l.mode, l.cadence_label, l.run_count, next_str
                        );
                        println!("  prompt: {}", l.self_prompt);
                        if let Some(sum) = &l.last_summary {
                            let one_line = sum.lines().next().unwrap_or("");
                            if !one_line.is_empty() {
                                println!("  last  : {}", one_line);
                            }
                        }
                    }
                }
            }
            if total == 0 {
                println!("No agent self-wakeup loops scheduled yet. Ask any agent in chat (e.g. `lastcorp ask CEO \"Set up an hourly KPI loop\" --llm`) to create one.");
            }
            Ok(())
        }
        "dogfood" => {
            sup.bootstrap().await?;
            let res = dogfood::run_dogfooder_guardian_cycle(&sup, true).await?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(())
        }
        "kpis" => {
            sup.bootstrap().await?;
            let scorecard = kpi_targets::compute_kpi_scorecard(&db).await?;
            if args.iter().any(|a| a == "--json") {
                println!("{}", serde_json::to_string_pretty(&scorecard)?);
            } else {
                println!(
                    "The Last Corporation — KPI Scorecard ({}/{} passing · evaluated {})\n\n{}",
                    scorecard.met_count,
                    scorecard.total_count,
                    scorecard.evaluated_at,
                    scorecard.markdown_table
                );
            }
            Ok(())
        }
        "north-stars" => {
            let sub = args.get(1).map(String::as_str).unwrap_or("list");
            if sub == "drive" {
                let res = north_star::run_proactive_north_star_driver(&sup, true).await?;
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                let goals = north_star::list_north_stars(&sup.db).await;
                println!("{}", serde_json::to_string_pretty(&goals)?);
            }
            Ok(())
        }
        "qualifications" => {
            let sub = args.get(1).map(String::as_str).unwrap_or("list");
            if sub == "run" {
                let target_slug = args.get(2).map(String::as_str);
                let res =
                    qualification_runner::run_isolated_qualification_pass(&sup, target_slug).await;
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                let dossiers = qualification_runner::list_qualification_dossiers(&sup.db).await;
                println!("{}", serde_json::to_string_pretty(&dossiers)?);
            }
            Ok(())
        }
        "alerts" => {
            let sub = args.get(1).map(String::as_str).unwrap_or("list");
            let matrix = if sub == "run" {
                rollout_chains::run_live_production_signal_intake(&sup, true).await
            } else {
                rollout_chains::read_live_alert_matrix(&sup.db).await
            };
            println!("{}", serde_json::to_string_pretty(&matrix)?);
            Ok(())
        }
        "eco-dogfood" => {
            let sub = args.get(1).map(String::as_str).unwrap_or("list");
            if sub == "run" {
                let rep = ecosystem_dogfood::run_ecosystem_journey_dogfood(&sup, true).await;
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else {
                let rep = ecosystem_dogfood::read_latest_ecosystem_dogfood(&sup.db).await;
                println!("{}", serde_json::to_string_pretty(&rep)?);
            }
            Ok(())
        }
        "github-quota" => {
            let snap = github_budget::get_rate_limit_snapshot().await;
            println!("{}", serde_json::to_string_pretty(&snap)?);
            Ok(())
        }
        other => {
            eprintln!("unknown subcommand '{}'. Run `lastcorp --help`.", other);
            std::process::exit(2);
        }
    }
}

fn parse_flag(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

/// Recognize a command help flag before creating a LastDB client or bootstrapping the company.
///
/// `--` remains an operand delimiter, and values and positional payloads remain opaque. Help is
/// recognized only where the command grammar is accepting options, never inside a message, brief,
/// conflict detail, project key, or other text payload.
fn command_help_requested(args: &[String]) -> bool {
    let Some(command) = args.first().map(String::as_str) else {
        return false;
    };
    let help = |arg: Option<&String>| matches!(arg.map(String::as_str), Some("--help" | "-h"));

    if help(args.get(1)) {
        return true;
    }
    match command {
        // The agent id is followed by free-form message text, so only a help token in the
        // agent-id slot is command help. `ask CEO --help` remains a literal message.
        "ask" | "chat" => return false,
        // Tool operations have an option-only suffix. Recognize trailing help before the client
        // can connect, but do not reinterpret a request id value as help.
        "tool" => {
            return help_in_options(args.get(2..).unwrap_or_default(), |option| {
                option == "--request-id"
            })
        }
        "project" => return project_help_requested(args),
        "router" => return router_help_requested(args),
        // `autonomy cap <number>` has a required positional operand, so `--help` in that slot
        // remains an invalid number rather than command help.
        "autonomy" => return false,
        // Agent actions are flag-only after their action token. Continue through that option
        // segment so `agent run --goal "..." --help` stays local, while option values remain
        // opaque below.
        "agent" => {
            if help(args.get(2)) {
                return true;
            }
            return help_in_options(args.get(2..).unwrap_or_default(), |option| {
                command_option_takes_value(command, args.get(1).map(String::as_str), option)
            });
        }
        _ => {}
    }

    help_in_options(&args[1..], |option| {
        command_option_takes_value(command, args.get(1).map(String::as_str), option)
    })
}

fn help_in_options<F>(args: &[String], takes_value: F) -> bool
where
    F: Fn(&str) -> bool,
{
    let mut index = 0;
    while let Some(arg) = args.get(index).map(String::as_str) {
        if arg == "--" {
            return false;
        }
        if matches!(arg, "--help" | "-h") {
            return true;
        }
        index += if takes_value(arg) { 2 } else { 1 };
    }
    false
}

fn project_help_requested(args: &[String]) -> bool {
    let action = args.get(1).map(String::as_str).unwrap_or_default();
    match action {
        // These forms consist entirely of literal project identifiers and text payloads.
        "show" | "conflict" => false,
        "launch" | "resume" | "resolve" => {
            if args.get(2).is_none() {
                return false;
            }
            let after_key = &args[3..];
            let starts_options = |args: &[String]| {
                args.first().is_some_and(|arg| {
                    matches!(arg.as_str(), "--workspace" | "--agent" | "--runtime")
                })
            };
            // The parser consumes at most one optional brief before runtime options.
            // Keep that operand opaque even when it is literally `--help`.
            let options = if starts_options(after_key) {
                after_key
            } else {
                after_key.get(1..).unwrap_or_default()
            };
            if starts_options(options) {
                return help_in_options(options, |option| {
                    command_option_takes_value("project", Some(action), option)
                });
            }
            false
        }
        _ => help_in_options(args.get(2..).unwrap_or_default(), |_| false),
    }
}

fn router_help_requested(args: &[String]) -> bool {
    match args.get(1).map(String::as_str).unwrap_or("status") {
        // The prompt is free-form; only the option suffix is help syntax.
        "run" => args
            .get(2)
            .is_some_and(|_| help_in_options(&args[3..], |option| option == "--tier")),
        // Model operands are enum-like command syntax, so help is valid at any incomplete
        // position instead of attempting a provider update after bootstrap.
        "model" => help_in_options(args.get(2..).unwrap_or_default(), |_| false),
        // Other router actions have option-free operands and accept help after the action.
        _ => help_in_options(args.get(2..).unwrap_or_default(), |_| false),
    }
}

fn command_option_takes_value(command: &str, nested: Option<&str>, option: &str) -> bool {
    match command {
        "serve" => option == "--port",
        "hire" => matches!(option, "--domain" | "--id" | "--title"),
        "propose" => matches!(option, "--title" | "--domain" | "--signal" | "--summary"),
        "project" => matches!(option, "--workspace" | "--agent"),
        "agent" => matches!(
            option,
            "--agent"
                | "--workspace"
                | "--project"
                | "--goal"
                | "--max-turns"
                | "--timeout-secs"
                | "--concurrency"
                | "--expected-run"
                | "--expected-coordinator"
                | "--request-id"
                | "--reason"
                | "--additional-turns"
                | "--work"
                | "--claim-generation"
                | "--result"
                | "--evidence"
                | "--disposition"
                | "--action"
                | "--outcome"
                | "--references-json"
                | "--message"
                | "--subject"
                | "--file"
                | "--policy-file"
                | "--hold-id"
                | "--expected-work-revision"
                | "--expected-worker-revision"
                | "--legacy-stop-evidence"
                | "--from"
                | "--to"
                | "--title"
                | "--mission"
                | "--replace"
                | "--keep"
        ),
        "intake" => matches!(option, "--scope" | "--file" | "--request-id"),
        "provider-host" => matches!(option, "--data-dir" | "--run"),
        "router" => match nested.unwrap_or_default() {
            "run" => matches!(option, "--tier"),
            _ => false,
        },
        "autonomy" => false,
        "shipped" => matches!(option, "--limit" | "--kind"),
        "ledger" => matches!(option, "--actor" | "--limit"),
        "inspect" | "execute" => false,
        _ => false,
    }
}

/// Self-healing rollover watchdog for `lastcorp serve`:
/// 1. If `lastdbd` restarts/upgrades and rotates `/tmp/lastdb-app-<session>/<n>`, the old
///    bound socket path disappears (`ENOENT`). Exiting cleanly lets `launchd` (`KeepAlive=true`)
///    respawn `lastcorp serve` through the `lastdb` app launcher onto the fresh socket.
/// 2. Under `LAST_CORP_SUPERVISED=1`, if `lastdb app upgrade` promotes a newer `current/source`
///    release on disk and no coding worker is active in-process, exit cleanly so `launchd`
///    rolls over to the upgraded binary.
fn spawn_serve_rollover_watchdog(socket_path: String, pid_file: String) {
    let supervised = env::var("LAST_CORP_SUPERVISED").ok().as_deref() == Some("1");
    let boot_exe_source = provider_host::startup_executable()
        .ok()
        .and_then(|p| p.parent().and_then(|d| d.parent()).map(|s| s.to_path_buf()));
    let current_link = {
        let apps_root = env::var("LASTDB_APPS_ROOT")
            .unwrap_or_else(|_| format!("{}/.local/share/lastdb-apps", config_env::home_dir()));
        std::path::PathBuf::from(apps_root)
            .join("lastcorp")
            .join("current")
            .join("source")
    };

    tokio::spawn(async move {
        let mut missing_socket_ticks = 0u8;
        let mut upgraded_binary_ticks = 0u8;
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;

            if !socket_path.is_empty() && !std::path::Path::new(&socket_path).exists() {
                missing_socket_ticks = missing_socket_ticks.saturating_add(1);
                if missing_socket_ticks >= 2 {
                    eprintln!(
                        "lastcorp serve: bound LastDB socket '{}' no longer exists (lastdbd restarted); exiting for clean supervisor respawn.",
                        socket_path
                    );
                    let _ = std::fs::remove_file(&pid_file);
                    std::process::exit(0);
                }
            } else {
                missing_socket_ticks = 0;
            }

            if supervised && !worker::any_worker_active_in_process() {
                if let (Some(boot_src), Ok(cur_src)) =
                    (&boot_exe_source, std::fs::canonicalize(&current_link))
                {
                    if &cur_src != boot_src {
                        upgraded_binary_ticks = upgraded_binary_ticks.saturating_add(1);
                        if upgraded_binary_ticks >= 3 {
                            eprintln!(
                                "lastcorp serve: installed current release moved to '{}'; exiting while idle for clean supervisor upgrade.",
                                cur_src.display()
                            );
                            let _ = std::fs::remove_file(&pid_file);
                            std::process::exit(0);
                        }
                        continue;
                    }
                }
            }
            upgraded_binary_ticks = 0;
        }
    });
}

fn print_shipped_row(d: &serde_json::Value) {
    let ts = d.get("timestamp").and_then(|v| v.as_str()).unwrap_or("");
    let badge = d.get("badge").and_then(|v| v.as_str()).unwrap_or("DONE");
    let actor = d.get("actor").and_then(|v| v.as_str()).unwrap_or("");
    let domain = d.get("domain").and_then(|v| v.as_str()).unwrap_or("");
    let title = d.get("title").and_then(|v| v.as_str()).unwrap_or("");
    let pr_url = d.get("pr_url").and_then(|v| v.as_str()).unwrap_or("");
    let sha = d.get("commit_sha").and_then(|v| v.as_str()).unwrap_or("");
    let route = d.get("route").and_then(|v| v.as_str()).unwrap_or("");

    let ref_tag = if !pr_url.is_empty() {
        pr_url.to_string()
    } else if !sha.is_empty() {
        format!("commit {}", sha)
    } else {
        domain.to_string()
    };
    let route_suffix = if route.is_empty() {
        String::new()
    } else {
        format!(" [{}]", route)
    };
    println!(
        "{:<20}  {:<21}  {:<22}  {} ({}){}",
        ts, badge, actor, title, ref_tag, route_suffix
    );
}

fn print_command_help(command: &str) {
    match command {
        "hire" => println!("usage: lastcorp hire --domain <REPO_OR_DOMAIN> [--id <AGENT_ID>] [--title <TITLE>]"),
        "propose" => println!("usage: lastcorp propose --title \"...\" --domain \"owner/repo\" --signal \"...\" [--summary \"...\"]"),
        "intake" => println!("usage: lastcorp intake set-policy --scope <DOMAIN_OR_PROJECT> --file <JSON> --request-id <ID> --confirm-clean-owned-workspace\n       lastcorp intake inspect --scope <DOMAIN_OR_PROJECT>\n       lastcorp intake dispatch <ORIGINAL_WORK_ID>\nTemplates contain schema_version, project, approved_parent, workspace, max_turns, wall_time_secs, concurrency and action_policy. A workspace is reserved for one root and is never automatically reset or recycled."),
        "execute" => println!("usage: lastcorp execute <ORIGINAL_WORK_ID> (common-runner owner; historical legacy work needs explicit transfer)"),
        "ask" | "chat" => println!("usage: lastcorp ask <AGENT_ID> \"<MESSAGE>\" [--llm]"),
        "project" => println!("usage: lastcorp project list | show <project> | launch <project> [brief] | resume <project> [brief] | conflict <project> <other> <detail> | resolve <project> [brief]"),
        "agent" => println!("usage: lastcorp agent run|manage --agent <id> --workspace <isolated-path> [--project <yard/slug>] [--goal <goal>] [--policy-file <JSON>] [--max-turns 6] [--timeout-secs 180]\n       lastcorp agent inspect|actions <id>\n       lastcorp agent message --agent <id> --expected-run <run> --request-id <id> --message <feedback> [--hold-id <blocking-hold>]\n       lastcorp agent policy --agent <root> --expected-run <run|none> --request-id <id> --file <JSON>\n       lastcorp agent hold|clear-hold --agent <root> --expected-run <run|none> --request-id <id> --hold-id <id> --reason <reason>\n       lastcorp agent run --agent <id> --workspace <path> --work <legacy-id> --expected-work-revision <revision> [--expected-worker-revision <revision|absent>] --confirm-legacy-stopped --legacy-stop-evidence <evidence>\n       lastcorp agent pause --agent <root> --expected-run <run> --expected-coordinator <id> --request-id <id> --reason <evidence>\n       lastcorp agent resume|reconcile|resolve <owner-options>\n       lastcorp agent rename --from <old-id> --to <new-id> [--title <title>] [--mission <text>] [--replace <old=new>]... [--keep <id-prefix>]...\n       lastcorp agent rename-repo --from <owner/old> --to <owner/new>\nMessages provide context; only native holds block external release actions."),
        "provider-host" => println!("usage: lastcorp provider-host install|serve --data-dir <private-app-data>\n       lastcorp provider-host status\n       lastcorp provider-host outcome --run <native-run-id> [--data-dir <private-app-data>]\nInstall from the native registry binary outside the app sandbox. The helper executes isolated Codex turns and never initializes LastDB or release credentials."),
        "tool-mcp" => println!("usage: lastcorp tool-mcp\nRun the scoped management MCP adapter over stdio. Requires an active native run capability; no database bootstrap or owner credentials."),
        _ => print_help(),
    }
}

fn print_help() {
    println!(
        "lastcorp — Agent-First Autonomous Software Company on LastDB\n\n\
         USAGE:\n\
           lastcorp serve [--port 3000]          Start autonomous loops + Agent-First Web UI\n\
           lastcorp status                       Show live LastDB company vitals\n\
           lastcorp kpis [--json]                Score live actuals against CEO/kpi-targets\n\
           lastcorp shipped [--limit N] [--watch] Live log of autonomous PRs, upgrades & audits\n\
           lastcorp dogfood                      Run headless Chromium UX/layout dogfood audit\n\
           lastcorp schemas                      Print typed LastDB schema declarations as JSON\n\
           lastcorp agents                       List all registered leadership & teammates\n\
           lastcorp inspect <AGENT_ID>           Inspect a teammate's charter, docs & ledger\n\
           lastcorp project [list|show|launch|resume|conflict|resolve] Work from registered projects\n\
           lastcorp agent [run|manage|inspect|actions|message|resume|reconcile|resolve]  Capable agents and owner controls\n\
           lastcorp intake [set-policy|inspect|dispatch] Native policy and original-work intake\n\
           lastcorp tool <operation> --request-id <id>  Run-scoped tool; JSON arguments on stdin\n\
           lastcorp tool-mcp                      Run-scoped management MCP over stdio\n\
           lastcorp ask <AGENT_ID> \"<MSG>\"       Talk directly to any teammate (--llm for CLI model)\n\
           lastcorp hire --domain <OWNER/REPO>   Register & spawn a new Domain Teammate\n\
           lastcorp propose --title ...          Submit a task through CEO -> CTO gate\n\
           lastcorp digest [--compile]           Print or compile today's COO Daily Briefing\n\
           lastcorp ledger [--actor <ID>]        Query immutable ActionLedger newest-first\n\
           lastcorp router status                Show LLM harnesses, credit status & sequence\n\
           lastcorp router probe [all|<ID>]      Run live credit probes across CLIs\n\
           lastcorp router order <p1,p2,p3,p4>   Reorder active LLM failover sequence\n\
           lastcorp router models [<ID>]         Show each tier's model (auto = newest available)\n\
           lastcorp router model <ID> <tier|all> <MODEL|auto>  Pin a model, or `auto` for the newest\n\
           lastcorp router run \"<PROMPT>\"        Dispatch a prompt via the credit-aware router\n\
           lastcorp loops [<AGENT_ID>|run|cancel] Inspect or run agent-authored self-wakeup loops\n\
           lastcorp north-stars [list|drive]     List CEO North Stars or drive one slice now\n\
           lastcorp qualifications [list|run]    List or run isolated lastdb-dev qualification passes\n\
           lastcorp alerts [list|run]            Inspect or probe live production surface matrix\n\
           lastcorp eco-dogfood [list|run]       Inspect or run clean-room multi-user ecosystem journeys\n\
           lastcorp github-quota                 Show live GitHub REST vs GraphQL rate limits & ETag savings\n\
           lastcorp autonomy [status|enable|tick|reconcile|upgrade-apps] Inspect or tune autonomy guardrails"
    );
}

/// `auto → gpt-6.1-terra` for an auto tier, or the pinned model name.
fn model_label(p: &serde_json::Value, key: &str) -> String {
    let stored = p.get(key).and_then(|v| v.as_str()).unwrap_or("");
    let effective = p
        .get(format!("{}_effective", key))
        .and_then(|v| v.as_str())
        .unwrap_or(stored);
    if p.get(format!("{}_auto", key)).and_then(|v| v.as_bool()) == Some(true) {
        format!("auto → {}", effective)
    } else {
        effective.to_string()
    }
}
