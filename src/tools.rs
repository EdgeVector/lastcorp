//! The tools an agent has. There are no permissions between agents: any agent may spawn,
//! message, inspect and stop the agents under it, and message anyone.
use crate::board;
use crate::company::{self, error, Alarm, Watch, LEFT, RESTING, WORKING};
use crate::lastdb::LastDbError;
use crate::project;
use crate::shifts::Runtime;
use crate::time_util::now_epoch_secs;
use lastdb_app_client::WriteItem;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

pub const GUIDE: &str = "\
- whoami {} : your own record.
- agents {include_left?, limit?} : everyone in the company, and how many finished workers were left out (left_workers). include_left: true includes the newest workers that left (limit default 100, at most 200).
- inspect {id} : one agent, with its notes and latest mail.
- spawn {name, short_name, instructions, card?, unlike?, desk?, employee?, wake?} : start a new agent under you; it starts working at once. short_name is what the owner's phone lists it as: 1 to 18 characters, plain words for its role, different from every other agent's. employee: true hires a permanent employee: instructions are its responsibilities, and it wakes up regularly (wake, default \"every 4h\") to ask what it can do next. Default false starts a worker for one job, which leaves when the job is done. An employee names the card on its board that the worker is for, and the card moves to Doing; several workers may share one card, and helpers of a worker are on the same card. A new worker sees what the last ones on its card reported. When 5 or more came back and the card is still open, the first call starts nobody and returns what they said; unlike is then what this worker does that they did not, and it runs on the model for deep reasoning. desk: \"own\" (default, a new empty directory) or \"mine\" (share your desk).
- assign {id, responsibilities?, wake?, short_name?} : change an employee under you, or the short_name of any agent under you. responsibilities replaces the whole text and is mailed to it. wake is how often it wakes up by itself (\"every 2h\", \"every day 9am\"), or \"off\" to give it a break: it then works only when mail arrives. New responsibilities or a new wake end a break. The first agent also assigns its own.
- board {id?, state?, project?, limit?} : look at a board: how many cards are in each column (done counts the newest 200), the open cards with the workers on them, and the newest finished ones. Dependency marks reflect records read at the time and may become stale. Default your own; id is any employee, or \"all\" for the whole company. state (next, doing, waiting or done) and project show only those cards; limit is how many finished ones (default 20, at most 200).
- card {title, serves, done_when, detail?, project?, to?} : put a card in Next on your board: one piece of work, whole enough to be finished and checked, never a step or a checkpoint. serves is the responsibility it serves, done_when what will prove it is done, project the project of that board it is part of. to asks another employee: the card goes on their board and they get mail; they decide.
- card_update {id, state?, waiting_on?, result?, link?, title?, serves?, done_when?, detail?, project?} : change or move a card on your board. state is next, doing, waiting or done. waiting needs waiting_on, which names who or what ends the wait: owner (only ask_owner sets that), another agent's id, the id of an open card or project, a pull request (#123), or a UTC day (2026-12-31) on which you look again (today or later in UTC); put `owner` alone and other explanation in `detail`; a few plain words may stand beside the other references. Dependency validation is a best-effort snapshot, not atomic with the card update; dependencies can change. done needs result: what was achieved and how you checked it. link is a pull request or a saved file.
- card_drop {id, why} : take a card off your board that will not be done. Whoever asked for it gets the reason.
- projects {id?} : the projects an employee drives, open and finished, and what waits for its review. Default your own.
- project {title, done_when, detail?, to?} : start a project: an outcome that can be reached, which takes several cards and which you drive to the end. done_when is what will prove it. to gives it to an employee whose supervisor you are.
- project_update {id, title?, done_when?, detail?, link?} : change an active project that you started, or that an employee under you drives, who then gets mail. Ask your supervisor to change one that you were given; the link goes with project_submit.
- project_submit {id, result, link?} : you think your project is done: result is what was achieved and how you checked it against done_when. Your supervisor gets it and decides. Its cards must be finished first.
- project_review {id, decision, why} : for a supervisor. complete: you checked the real result against done_when yourself. back: it is not done, and why says what is missing. drop: it will not be done; this also ends an active project. You may drop an active project that you started for yourself; your supervisor gets the reason.
- save_file {name, text} : create a text deliverable directly in LastDB. Return the resulting link verbatim in mail, notes or reports.
- publish_file {path} : save an existing binary or text output (up to 32 MiB) from your desk or its deliverables/ folder in LastDB. Use the returned link, never a local path.
- read_file {id} : read a saved text file back (up to 128 KiB), or stage a binary/image file under inbox/ in your desk and return staged_path and media_type. id is the file's id or its /files/ link. Use it to check a deliverable instead of trusting a report.
- send {to, subject?, body, priority?} : mail to an agent id, \"parent\" or \"owner\". priority is urgent, normal (default) or low: a hint to the recipient's secretary, which decides whether the mail interrupts. Mail always wakes a resting recipient.
- ask_owner {question, needs, recommendation, meanwhile, search, lookup?, checked?, card?} : the only way to ask the owner something. needs is why only the owner can decide: spend, public, commitment, irreversible, against_decision, goal, or step: something that only the owner can do, such as a sign-in or a setting in an outside account, a payment, or an action on a device in their hands. For a step, question is what you need them to do, in one plain sentence; recommendation is how, with links, in the order to do it; and card is required. One call for one step or one decision: never put a step inside a question, because a yes to the question does not do the step. meanwhile is what goes on without the answer. search lists 2 to 4 short phrases for the subject. The first call sends nothing: it looks in Brain and the company's repositories and returns what it found. If that does not settle it, repeat the call with lookup and checked. card is the card that waits for the answer, on your board or on another board where it waits for you: it moves to Waiting for the owner with the question. Name it whenever work waits.\n\
- mail {limit?} : your latest mail, read and unread.
- note {text} : write a note for your future turns. notes {limit?} : read them.
- alarm {when, what} : wake yourself later. when: \"in 10m\", \"every 1h\", \"9am\", \"every day 9am\" or an RFC 3339 time.
- alarm_cancel {id} : cancel one alarm.
- watch {schema, hash?, what} : wake when records of a LastDB schema that LastCorp may read change (its own schemas, for example CommMessage).
- unwatch {id} : stop one watch, or one wait for a pull request.
- headline {text} : your status line on the owner's phone: one plain sentence for the owner about what you are doing or last finished, at most 90 characters, with no code, hashes, revision ids or internal verdict words. Set it before you end a turn whenever that changed.\n\
- rest {until?} : end your shift until mail arrives (or until the time, written like an alarm).
- secretary {instructions?, interrupt_from?, max_hold?} : configure your secretary. Outside an owner-answer turn, the owner, urgent mail from your boss or named senders, alarms and watches interrupt at once. Depending on the installed version, nonurgent mail from your boss or named senders either interrupts at once or is sorted. Your secretary sorts other mail and may interrupt or queue it as high, normal or low according to your instructions (for example \"interrupt me for build failures; progress reports can wait\"). While answering the owner, only owner or boss mail can interrupt; other mail, alarms and watches wait without a hold limit. interrupt_from lists agent ids whose urgent mail interrupts at once when eligible; max_hold (for example \"2m\", at most \"1h\") limits queued mail outside owner-answer turns (default 5m). No arguments: read the settings and recent decisions.
- leave {result} : your job is done for good; your parent gets the result, which is your report: do not also send a separate message. Agents under you move to your parent. If more work may still come to you (review fixes, questions, a next round), send your result and rest instead; whoever started you can stop you when it is over.
- stop {id} : stop an agent under you, and everyone under it. The open cards and projects of an employee go to its boss, also a project that waits for review.
- charter {} : read the company charter and culture.
- app {app, args, stdin?} : run an installed app's command line, for example {\"app\":\"brain\",\"args\":[\"ask\",\"...\"]}.
- screen_control {kind, ...} : perform one visible, bounded macOS screen action during this authenticated turn. Fixed kinds are move_pointer, left_click, key_press and scroll. The result has a unique receipt; unknown_no_retry means the action may have happened and must not be retried.
- work {repo, paths?} : who else is working on a repository right now: the owner's current situation notes, claims, unfinished work in worktrees on this machine, and open pull requests. With paths (files or directories you want to change) it says whether anyone is in the way.
- claim {repo, topic, paths} : tell every other agent on this machine that you, or the agents under you, are changing these files. A claim covers everyone under the agent that made it. topic is a short lowercase name for the change. It lasts two hours; repeat it to renew it or add paths. release {repo, topic} : end it when the change is merged or given up.
- github_clone {repo} : clone owner/name into your desk (or fetch it again).
- github_push {path, branch, force?} : push a committed branch from a clone in your desk.
- github_open_pr {repo, branch, title?, body?, base?, draft?, one_piece?} : open a pull request, or update an open one of your team (returns the open one if it exists; updates title and body when given; marks your team's draft ready when called without draft, so pass draft true to keep a draft as a draft; with draft true makes an open one of your team a draft again, which holds it: nobody merges a draft). A change to a LastDB app reaches people only when the version in its lastdb-app.json goes up: raise it in the pull request, or in one that follows for several changes. One that adds more than 1500 lines is refused, also as a draft, until you cut it into parts; one_piece says why no part can be merged alone.
- github_pr {repo, number} : state, whose it is (everyone here and the owner share one GitHub account, so its author there says nothing), mergeability, required checks, reviews, open_review_comments (remarks on lines of the change that nobody has resolved), comments (each marked from_lastcorp_agent when an agent posted it). For a merged one, installed_here says which signed release this computer runs and whether that release includes it.
- github_wait {repo, number, until?, what} : rest or do other work until a pull request needs you. until is checks (default: all checks passed, or one failed) or merged; it also ends when the pull request is closed. A wait for the merge of your own draft, or of one whose author under you has left, is refused: finish it instead. LastCorp looks once a minute and sends you one message. github_open_pr sets the wait for the checks by itself; after a later github_push set it again.
- github_merge_plan {repo, number, expected_head?, acceptance_id?} : read-only pull request snapshot, with what you still have to do in `next`; it never reports merge eligibility.
- github_merge {repo, number, expected_head?, acceptance_id?, method?} : always refuses without a GitHub mutation. The owner, or the repository's own merge automation, merges outside this company; no agent does, so do not look for one. Your part is to keep the pull request ready: github_merge_plan says what is missing. When an agent under you has left, its branches and pull requests are yours to finish: update, push or close them yourself.
- github_close_pr {repo, number, reason} : close a pull request that you or an agent under you opened with github_open_pr, without a merge, for example to replace it. Yours to decide: do not ask the owner. The reason goes on the pull request as a comment; the branch stays, and it can be opened again.
- github_answer_review {repo, number, thread, body, resolve?} : answer one of open_review_comments on your team's pull request and resolve it. thread is its id there. body says which commit repaired it, or why the code is right as it is; check that before you answer. resolve false only answers. A person's comment stays open for them.
- github_comment {repo, number, body} : comment on a pull request or issue; the comment is marked as coming from a LastCorp agent and not the owner.
- github_search {text} : find files in all of the company's repositories that mention these words, to see what is already built or documented.\n\
- github_read {path} : one GitHub API read, for example repos/owner/name/issues?state=open.
";

fn text(args: &Value, key: &str, max: usize) -> Result<String, LastDbError> {
    let value = args[key].as_str().unwrap_or("").trim();
    if value.is_empty() || value.len() > max {
        return Err(error(
            400,
            "invalid_arguments",
            format!("`{key}` needs 1-{max} bytes"),
        ));
    }
    Ok(value.to_string())
}

fn optional(args: &Value, key: &str, max: usize) -> Result<Option<String>, LastDbError> {
    match args[key].as_str().map(str::trim) {
        None | Some("") => Ok(None),
        Some(v) if v.len() <= max => Ok(Some(v.to_string())),
        Some(_) => Err(error(
            400,
            "invalid_arguments",
            format!("`{key}` is longer than {max} bytes"),
        )),
    }
}

fn limit(args: &Value, default: usize, max: usize) -> usize {
    args["limit"]
        .as_u64()
        .map(|n| n as usize)
        .unwrap_or(default)
        .clamp(1, max)
}

fn short_id(prefix: &str) -> String {
    format!(
        "{prefix}-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    )
}

/// The `short_name` argument: a few words that fit in a list on a phone.
fn short_name(args: &Value) -> Result<Option<String>, LastDbError> {
    let name = optional(args, "short_name", 200)?;
    if name
        .as_deref()
        .is_some_and(|n| n.chars().count() > 18 || n.chars().any(char::is_control))
    {
        return Err(error(
            400,
            "invalid_arguments",
            "`short_name` needs 1-18 characters on one line",
        ));
    }
    Ok(name)
}

/// Only an employee has a board.
fn own_board(agent: &company::Agent) -> Result<(), LastDbError> {
    if agent.is_employee() {
        return Ok(());
    }
    Err(error(
        403,
        "no_board",
        "A worker has no board; tell your employee what you found",
    ))
}

/// The open cards of an employee, one line each.
async fn card_lines(rt: &Runtime, id: &str) -> Result<(Vec<String>, Option<String>), LastDbError> {
    let cards = board::open_cards(&rt.db, id).await?;
    let agents = rt.roster_snapshot().await?;
    let dependencies = board::awaited(&rt.db, &cards).await;
    let warning = dependencies.as_ref().err().map(|e| {
        format!("Waiting dependency validity is unknown: {}. Retry board and check dependencies before acting on waits.", e.message)
    });
    let lines = cards
        .iter()
        .map(|c| match &dependencies {
            Ok((awaited_cards, awaited_projects)) => {
                board::line(c, &agents, awaited_cards, awaited_projects)
            }
            Err(_) => board::line_unknown_wait(c, &agents),
        })
        .collect();
    Ok((lines, warning))
}

/// True when `boss` is above `id`, at any depth.
fn is_under(agents: &[company::Agent], id: &str, boss: &str) -> bool {
    let parent = |id: &str| {
        agents
            .iter()
            .find(|a| a.id == id)
            .and_then(|a| a.parent.clone())
    };
    let mut cursor = parent(id);
    while let Some(p) = cursor {
        if p == boss {
            return true;
        }
        cursor = parent(&p);
    }
    false
}

pub async fn handle(
    rt: &Arc<Runtime>,
    me: &str,
    op: &str,
    args: &Value,
) -> Result<Value, LastDbError> {
    let db = &rt.db;
    let (agent, _) = company::read_agent(db, me)
        .await?
        .ok_or_else(|| error(404, "agent_not_found", "Your agent record is gone"))?;
    let desk = PathBuf::from(&agent.desk);
    match op {
        "whoami" => Ok(agent.view()),
        "agents" => {
            // Keep 16 KiB headroom below the 256 KiB native wire and MCP stdio frame limits,
            // counting JSON string escaping when the native reply is embedded in MCP text.
            const AGENTS_BYTE_BUDGET: usize = 240 * 1024;
            let include_left = args["include_left"].as_bool().unwrap_or(false);
            let max_left = limit(args, 100, 200);
            let all_agents = rt.roster_snapshot().await?;
            let active = rt.active().await;
            let wire_cost = |v: &Value| -> usize {
                let raw = v.to_string();
                raw.len() + raw.bytes().filter(|&b| b == b'"' || b == b'\\').count() + 1
            };
            let entry_of = |a: &company::Agent| -> Value {
                let summary: String = a.summary.chars().take(300).collect();
                let result_truncated = a
                    .result
                    .as_ref()
                    .is_some_and(|result| result.chars().count() > 300);
                let result = a
                    .result
                    .as_ref()
                    .map(|result| result.chars().take(300).collect::<String>());
                json!({"id": a.id, "name": a.name, "short_name": a.short_name,
                    "parent": a.parent, "state": a.state,
                    "in_turn": active.contains(&a.id), "summary": summary, "result": result,
                    "result_truncated": result_truncated,
                    "employee": a.is_employee(), "on_break": a.on_break,
                    "wake": a.wake().map(|w| w.when.as_str())})
            };
            let mut entries: Vec<Option<Value>> = Vec::with_capacity(all_agents.len());
            let mut left_worker_indices: Vec<usize> = Vec::new();
            let mut used_bytes: usize = 0;
            for (idx, a) in all_agents.iter().enumerate() {
                if a.state != LEFT || a.is_employee() {
                    let v = entry_of(a);
                    used_bytes = used_bytes.saturating_add(wire_cost(&v));
                    entries.push(Some(v));
                } else {
                    left_worker_indices.push(idx);
                    entries.push(None);
                }
            }
            let total_left_workers = left_worker_indices.len();
            let mut included_left_count = 0usize;
            if include_left {
                left_worker_indices.sort_by(|&i, &j| {
                    let a = &all_agents[i];
                    let b = &all_agents[j];
                    (&b.updated_at, &b.created_at, &b.id).cmp(&(
                        &a.updated_at,
                        &a.created_at,
                        &a.id,
                    ))
                });
                for idx in left_worker_indices.into_iter().take(max_left) {
                    let v = entry_of(&all_agents[idx]);
                    let cost = wire_cost(&v);
                    if used_bytes.saturating_add(cost) > AGENTS_BYTE_BUDGET {
                        break;
                    }
                    used_bytes += cost;
                    entries[idx] = Some(v);
                    included_left_count += 1;
                }
            }
            let list: Vec<Value> = entries.into_iter().flatten().collect();
            let omitted_count = total_left_workers - included_left_count;
            Ok(json!({"agents": list, "left_workers": omitted_count}))
        }
        "inspect" => {
            let id = text(args, "id", 64)?;
            let (other, _) = company::read_agent(db, &id)
                .await?
                .ok_or_else(|| error(404, "agent_not_found", format!("No agent {id}")))?;
            let notes = company::recent_notes(db, &id, 15).await?;
            let mail = company::recent_mail(db, &id, 10).await?;
            Ok(json!({"agent": other.view(), "notes": notes, "mail": mail}))
        }
        "spawn" => {
            let name = text(args, "name", 80)?;
            let instructions = text(args, "instructions", 20_000)?;
            let hires = args["employee"].as_bool().unwrap_or(false);
            let unlike = optional(args, "unlike", 500)?;
            let instructions = match &unlike {
                Some(unlike) if !hires => {
                    format!("{instructions}\n\nDifferent from the workers before you: {unlike}")
                }
                _ => instructions,
            };
            let card = match optional(args, "card", 64)? {
                _ if hires => None,
                // A helper works on the card that the worker who starts it is on.
                _ if !agent.is_employee() => agent.card.clone(),
                Some(id) => {
                    let card = board::get(db, &id).await?;
                    board::check_mine(&card, me)?;
                    if !card.is_open() {
                        return Err(error(409, "card_done", format!("Card {id} is finished")));
                    }
                    if unlike.is_none() {
                        let everyone = rt.roster_snapshot().await?;
                        let back = board::came_back(&id, &everyone);
                        if back.len() >= board::MANY_WORKERS {
                            return Err(error(
                                409,
                                "many_workers",
                                format!(
                                    "Nobody was started. {} workers came back from card {id}, and it is still open. The last ones said:\n{}\
A worker with the same job comes back with the same answer. So look first: can a part ship by itself? Make it its own card and start a worker on that. Is a point undecided? Decide it, and write it in the card's `detail`. Does it need the owner's yes? `ask_owner` with this card. Will it not be done? `card_drop`. \
If this worker does something that these did not, such as reviewing a new change, repeat the call with `unlike`: what is different this time, in one sentence.",
                                    back.len(),
                                    board::last_results(&back)
                                ),
                            ));
                        }
                    }
                    Some(id)
                }
                None => {
                    let (cards, warning) = card_lines(rt, me).await?;
                    let message = match cards.as_slice() {
                        [] => "Name the `card` that this worker is for. Your board has no open card: add one with `card` first".to_string(),
                        open => format!(
                            "Name the `card` on your board that this worker is for. Your open cards:\n{}",
                            open.join("\n")
                        ),
                    };
                    return Err(error(
                        400,
                        "card_needed",
                        match warning {
                            Some(warning) => format!("{message}\n{warning}"),
                            None => message,
                        },
                    ));
                }
            };
            let id = company::new_agent_id(&name);
            let child_desk = match args["desk"].as_str().unwrap_or("own") {
                "mine" | "share" | "parent" => desk.clone(),
                _ => {
                    let d = company::desks_root().join(&id);
                    std::fs::create_dir_all(&d).map_err(|e| error(500, "desk", e.to_string()))?;
                    d
                }
            };
            let mut child = company::new_agent(
                &id,
                &name,
                Some(me),
                &instructions,
                &child_desk.display().to_string(),
            );
            child.short_name = short_name(args)?.unwrap_or_default();
            child.employee = hires;
            child.card = card.clone();
            match optional(args, "wake", 100)? {
                Some(_) if !child.employee => {
                    return Err(error(
                        400,
                        "invalid_arguments",
                        "Only an employee has a `wake`; a worker does one job and leaves",
                    ))
                }
                Some(when) => child.set_wake(&when)?,
                None if child.employee => child.set_wake(company::DEFAULT_WAKE)?,
                None => {}
            }
            let subject = format!("You were started by {}", agent.name);
            let start = || -> Result<Vec<WriteItem>, LastDbError> {
                let mail = company::mail_write(me, &id, "hired", &subject, &instructions, "")?.1;
                Ok(vec![company::agent_write(&child, None)?, mail])
            };
            // The card first: when the worker then cannot start, the board shows that nobody is
            // on the card, and a second try is safe.
            if let Some(card) = card.as_deref().filter(|_| agent.is_employee()) {
                board::update(db, card, |c| {
                    board::check_mine(c, me)?;
                    c.move_to(board::DOING);
                    Ok(Vec::new())
                })
                .await?;
            }
            // The worker and its first mail: both or none.
            db.write_list(start()?).await?;
            let _ = rt.publish_agents(std::slice::from_ref(&child)).await;
            rt.nudge(Some(&id));
            Ok(
                json!({"id": id, "name": name, "desk": child_desk, "state": WORKING, "employee": child.employee, "card": card}),
            )
        }
        "assign" => {
            let id = text(args, "id", 64)?;
            let duties = optional(args, "responsibilities", 20_000)?;
            let wake = optional(args, "wake", 100)?;
            let short = short_name(args)?;
            let role = duties.is_some() || wake.is_some();
            if !role && short.is_none() {
                return Err(error(
                    400,
                    "invalid_arguments",
                    "Give `responsibilities`, `wake` or `short_name`",
                ));
            }
            let own = id == me;
            let allowed = if own {
                agent.parent.is_none()
            } else {
                is_under(&rt.roster_snapshot().await?, &id, me)
            };
            if !allowed {
                return Err(error(
                    403,
                    "not_yours",
                    "You can assign only agents under you; ask your boss to change your own role",
                ));
            }
            let mut was_on_break = false;
            let changed = company::update_agent(db, &id, |a| {
                if a.state == LEFT {
                    return Err(error(
                        409,
                        "agent_left",
                        format!("{id} has left the company"),
                    ));
                }
                if role && !a.is_employee() {
                    return Err(error(
                        409,
                        "not_an_employee",
                        "A worker does one job; hire an employee for a lasting role",
                    ));
                }
                was_on_break = a.on_break;
                if let Some(short) = &short {
                    a.short_name = short.clone();
                }
                if let Some(duties) = &duties {
                    a.instructions = duties.clone();
                    a.on_break = false;
                }
                if let Some(when) = &wake {
                    a.set_wake(when)?;
                }
                if a.needs_wake() {
                    a.set_wake(company::DEFAULT_WAKE)?;
                }
                Ok(())
            })
            .await?;
            let _ = rt.publish_agents(std::slice::from_ref(&changed)).await;
            let back = was_on_break && !changed.on_break;
            // A resting employee needs no mail about its break: the mail would wake it. A
            // working one does, because its running turn does not know about the break.
            let pause = changed.on_break
                && !was_on_break
                && (changed.state == WORKING || rt.active().await.contains(&id));
            if !own && (duties.is_some() || back || pause) {
                let (subject, body) = match &duties {
                    Some(duties) => ("Your responsibilities changed", duties.as_str()),
                    None if back => ("Your break is over", company::WAKE_QUESTION),
                    None => (
                        "Take a break now",
                        "You are on a break from now on. Start nothing new, stop your workers, leave what is unfinished as open cards on your board, then rest.",
                    ),
                };
                company::send(db, me, &id, "role", subject, body).await?;
                rt.nudge(Some(&id));
            }
            let mut reply = json!({"id": id, "short_name": changed.short_name, "responsibilities": changed.instructions,
                "on_break": changed.on_break, "wake": changed.wake()});
            // What a break would leave lying.
            if changed.on_break {
                match card_lines(rt, &id).await {
                    Ok((cards, warning)) => {
                        reply["open_cards"] = json!(cards);
                        if let Some(warning) = warning {
                            reply["open_cards_warning"] = json!(warning);
                        }
                    }
                    Err(_) => {
                        reply["open_cards_warning"] =
                            json!("Board unavailable; open cards could not be listed.")
                    }
                }
                match project::one(db, &id, 0).await {
                    Ok(open) => {
                        reply["open_projects"] =
                            json!(open.iter().map(project::line).collect::<Vec<_>>());
                    }
                    Err(_) => {
                        reply["open_projects_warning"] =
                            json!("Projects unavailable; open projects could not be listed.")
                    }
                }
            }
            Ok(reply)
        }
        "board" => {
            let id = match optional(args, "id", 64)? {
                Some(id) => id,
                None if agent.is_employee() => me.to_string(),
                None => {
                    return Err(error(
                        400,
                        "no_board",
                        "A worker has no board; give the `id` of an employee",
                    ))
                }
            };
            let state = optional(args, "state", 20)?;
            if let Some(state) = &state {
                board::check_state(state)?;
            }
            let project = optional(args, "project", 64)?;
            let agents = rt.roster_snapshot().await?;
            let done = limit(args, board::DONE_SHOWN, board::DONE_ALL);
            let mut cards = if id == "all" {
                board::all(db, board::DONE_ALL).await?
            } else if agents.iter().any(|a| a.id == id && a.is_employee()) {
                board::one(db, &id, board::DONE_ALL).await?
            } else {
                return Err(error(404, "no_board", format!("No employee {id}")));
            };
            cards.retain(|c| project.as_ref().is_none_or(|p| c.project == *p));
            let count = |state: &str| cards.iter().filter(|c| c.state == state).count();
            let mut reply = json!({"board": id, "count": {"next": count(board::NEXT),
                "doing": count(board::DOING), "waiting": count(board::WAITING), "done": count(board::DONE)}});
            let dependencies = board::awaited(db, &cards).await;
            if let Err(e) = &dependencies {
                reply["waiting_dependency_warning"] = json!(format!("Waiting dependency validity is unknown: {}. Retry board or inspect the named dependencies before acting on waits.", e.message));
            }
            let shown = |open: bool| -> Vec<Value> {
                cards
                    .iter()
                    .filter(|c| c.is_open() == open)
                    .filter(|c| state.as_ref().is_none_or(|s| c.state == *s))
                    .take(if open { usize::MAX } else { done })
                    .map(|c| match &dependencies {
                        Ok((cards, projects)) => board::view_with_wait(c, &agents, cards, projects),
                        Err(_) => {
                            let mut value = board::view(c, &agents);
                            if c.state == board::WAITING {
                                value["nobody_ends_wait"] = Value::Null;
                            }
                            value
                        }
                    })
                    .collect()
            };
            reply["open"] = json!(shown(true));
            reply["done"] = json!(shown(false));
            Ok(reply)
        }
        "card" => {
            own_board(&agent)?;
            let to = optional(args, "to", 64)?.unwrap_or_else(|| me.to_string());
            if to == company::OWNER {
                return Err(error(
                    400,
                    "owner_has_no_board",
                    "The owner has no board: use ask_owner, with `card` for the work that waits",
                ));
            }
            let mut card = board::Card::new(&to, &board::title(&text(args, "title", 1000)?)?);
            card.serves = text(args, "serves", board::LINE)?;
            card.done_when = text(args, "done_when", board::LINE)?;
            card.detail = optional(args, "detail", board::DETAIL)?.unwrap_or_default();
            card.project = optional(args, "project", 64)?.unwrap_or_default();
            if to == me {
                board::add(db, &card, None).await?;
            } else {
                card = board::ask(db, me, card).await?;
                rt.nudge(Some(&to));
            }
            Ok(json!({"card": card}))
        }
        "card_update" => {
            own_board(&agent)?;
            let id = text(args, "id", 64)?;
            let state = optional(args, "state", 20)?;
            if let Some(state) = &state {
                board::check_state(state)?;
            }
            let new_title = optional(args, "title", 1000)?
                .map(|t| board::title(&t))
                .transpose()?;
            let waiting_on = optional(args, "waiting_on", board::LINE)?;
            let result = optional(args, "result", board::RESULT)?;
            let link = optional(args, "link", board::LINE)?;
            let serves = optional(args, "serves", board::LINE)?;
            let done_when = optional(args, "done_when", board::LINE)?;
            let detail = optional(args, "detail", board::DETAIL)?;
            let part_of = optional(args, "project", 64)?;
            let card = board::update_check_wait(db, &id, |c| {
                board::check_mine(c, me)?;
                let need = c.need().map(str::to_string);
                for (field, new) in [
                    (&mut c.title, &new_title),
                    (&mut c.result, &result),
                    (&mut c.link, &link),
                    (&mut c.serves, &serves),
                    (&mut c.done_when, &done_when),
                    (&mut c.detail, &detail),
                    (&mut c.project, &part_of),
                ] {
                    if let Some(new) = new {
                        *field = new.clone();
                    }
                }
                if let Some(state) = &state {
                    c.move_to(state);
                }
                if let Some(what) = &waiting_on {
                    if c.state != board::WAITING {
                        return Err(error(
                            400,
                            "invalid_arguments",
                            "`waiting_on` goes with state waiting",
                        ));
                    }
                    // A wait that the owner never heard of would last for ever.
                    if what.trim() == company::OWNER && c.waiting_on.trim() != company::OWNER {
                        return Err(error(
                            409,
                            "owner_not_asked",
                            "The owner does not know that this card waits for them. Use ask_owner with this id as `card`: it sends the question or the step, and moves the card. To look again later without the owner, name a UTC day",
                        ));
                    }
                    c.waiting_on = what.clone();
                }
                // New detail does not hide what the owner is asked for.
                if let (Some(need), Some(_)) = (&need, &detail) {
                    c.set_need(need);
                }
                c.keep_need();
                if c.state == board::WAITING && c.waiting_on.is_empty() {
                    return Err(error(
                        400,
                        "invalid_arguments",
                        "waiting needs `waiting_on`: owner, another agent's id, the id of an open card or project, a pull request (#123), or a UTC day (2026-12-31) on which you look again (today or later in UTC)",
                    ));
                }
                if c.state == board::DONE && c.result.is_empty() {
                    return Err(error(
                        400,
                        "invalid_arguments",
                        "done needs `result`: what was achieved and how you checked it",
                    ));
                }
                Ok(Vec::new())
            })
            .await?;
            Ok(json!({"card": card}))
        }
        "card_drop" => {
            let id = text(args, "id", 64)?;
            let why = text(args, "why", board::RESULT)?;
            let (card, told) = board::drop_card(db, me, &id, &why).await?;
            if let Some(to) = &told {
                if to == company::OWNER {
                    rt.wrote_owner(me).await;
                }
                rt.nudge(Some(to));
            }
            Ok(json!({"dropped": card.card_id, "told": told}))
        }
        "projects" => {
            let id = optional(args, "id", 64)?.unwrap_or_else(|| me.to_string());
            let agents = rt.roster_snapshot().await?;
            if !agents.iter().any(|a| a.id == id && a.is_employee()) {
                return Err(error(404, "no_projects", format!("No employee {id}")));
            }
            let (open, done): (Vec<_>, Vec<_>) = project::one(db, &id, project::DONE_SHOWN)
                .await?
                .into_iter()
                .partition(|p| p.is_open());
            let review = project::to_review(db, &id).await?;
            Ok(
                json!({"driver": id, "open": project::views(&open), "finished": project::views(&done),
                "to_review": project::views(&review)}),
            )
        }
        "project" => {
            own_board(&agent)?;
            let to = optional(args, "to", 64)?.unwrap_or_else(|| me.to_string());
            let new = project::checked(
                &to,
                me,
                &text(args, "title", 1000)?,
                &text(args, "done_when", board::LINE)?,
                &optional(args, "detail", board::DETAIL)?.unwrap_or_default(),
            )?;
            let new = project::add(db, me, new).await?;
            if to != me {
                rt.nudge(Some(&to));
            }
            Ok(json!({"project": new}))
        }
        "project_update" => {
            let change = project::Change {
                title: optional(args, "title", 1000)?
                    .map(|t| board::title(&t))
                    .transpose()?,
                done_when: optional(args, "done_when", board::LINE)?,
                detail: optional(args, "detail", board::DETAIL)?,
                link: optional(args, "link", board::LINE)?,
            };
            let id = text(args, "id", 64)?;
            let changed = project::edit(db, me, &id, &change).await?;
            if changed.driver != me {
                rt.nudge(Some(&changed.driver));
            }
            Ok(json!({"project": changed}))
        }
        "project_submit" => {
            let id = text(args, "id", 64)?;
            let result = text(args, "result", board::RESULT)?;
            let link = optional(args, "link", board::LINE)?;
            let sent = project::submit(db, me, &id, &result, link.as_deref()).await?;
            if sent.reviewer == company::OWNER {
                rt.wrote_owner(me).await;
            }
            rt.nudge(Some(&sent.reviewer));
            Ok(json!({"project": sent}))
        }
        "project_review" => {
            let id = text(args, "id", 64)?;
            let decision = project::Decision::parse(&text(args, "decision", 20)?)?;
            let why = text(args, "why", board::RESULT)?;
            let decided = project::review(db, me, &id, decision, &why).await?;
            rt.nudge(Some(&decided.driver));
            Ok(json!({"project": decided}))
        }
        "save_file" | "publish_file" => {
            let doc = if op == "save_file" {
                let name = text(args, "name", 255)?;
                let content = args["text"]
                    .as_str()
                    .ok_or_else(|| error(400, "file_text", "Provide text for the file"))?;
                crate::files::save(db, me, &name, content.as_bytes()).await?
            } else {
                let path = PathBuf::from(text(args, "path", 4096)?);
                crate::files::publish(db, me, &desk, &path).await?
            };
            Ok(json!({"id":doc.id(), "link":doc.link(), "file":doc}))
        }
        "read_file" => {
            let raw = text(args, "id", 1000)?;
            let trimmed = raw.trim_end_matches(')').trim_end_matches("/download");
            let id = trimmed.rsplit('/').next().unwrap_or("");
            let (doc, bytes) = crate::files::load(db, id).await?;
            let inline_text = (bytes.len() <= 128 * 1024 && !bytes.contains(&0))
                .then_some(bytes.as_slice())
                .and_then(|s| std::str::from_utf8(s).ok());
            if let Some(content) = inline_text {
                return Ok(json!({"file": doc, "text": content}));
            }
            std::fs::create_dir_all(&desk).map_err(|e| error(500, "desk", e.to_string()))?;
            let doc_id = doc.id();
            let media = crate::files::media_type(&doc.name, &bytes);
            let rel_path = crate::files::stage_inbox_file(&desk, &doc_id, &doc, &bytes)?;
            Ok(json!({
                "file": doc,
                "media_type": media,
                "staged_path": rel_path,
            }))
        }
        "send" => {
            let to = text(args, "to", 64)?;
            let to = match to.as_str() {
                "parent" => {
                    company::present_ancestor(&rt.roster_snapshot().await?, agent.parent.as_deref())
                }
                other => other.to_string(),
            };
            if to != company::OWNER {
                let (target, _) = company::read_agent(db, &to)
                    .await?
                    .ok_or_else(|| error(404, "agent_not_found", format!("No agent {to}")))?;
                if target.state == LEFT {
                    return Err(error(
                        409,
                        "agent_left",
                        format!("{to} has left the company"),
                    ));
                }
            }
            if to == me {
                return Err(error(
                    400,
                    "send_to_self",
                    "Write a note instead of mail to yourself",
                ));
            }
            if to == company::OWNER && args["needs_answer"] != json!(false) {
                return Err(error(
                    400,
                    "owner_question",
                    "Mail to the owner says whether it needs an answer. A report or a reply: add \"needs_answer\": false. A question, a decision or an approval: use ask_owner, which first looks for the answer.",
                ));
            }
            let body = text(args, "body", 60_000)?;
            let body = crate::files::report(db, me, &desk, &body, None).await?;
            let subject =
                optional(args, "subject", 300)?.unwrap_or_else(|| body.chars().take(80).collect());
            let priority = match optional(args, "priority", 10)?.as_deref() {
                None | Some("normal") => "",
                Some("urgent") => "urgent",
                Some("low") => "low",
                Some(_) => return Err(error(400, "bad_args", "priority is urgent, normal or low")),
            };
            let id = company::send_with_priority(db, me, &to, "message", &subject, &body, priority)
                .await?;
            if to == company::OWNER {
                rt.wrote_owner(me).await;
            }
            rt.nudge(Some(&to));
            Ok(json!({"sent": id, "to": to}))
        }
        "ask_owner" => crate::ask::ask_owner(rt, me, &desk, args).await,
        "mail" => {
            let mail = company::recent_mail(db, me, limit(args, 20, 100)).await?;
            rt.saw(me, &mail).await;
            Ok(json!({"mail": mail}))
        }
        "note" => {
            let body =
                crate::files::report(db, me, &desk, &text(args, "text", 20_000)?, None).await?;
            company::add_note(db, me, &body).await?;
            Ok(json!({"noted": true}))
        }
        "notes" => Ok(json!({"notes": company::recent_notes(db, me, limit(args, 25, 200)).await?})),
        "alarm" => {
            let when = text(args, "when", 100)?;
            let what = text(args, "what", 1000)?;
            let (next_at, every_secs) = company::parse_when(&when)?;
            let alarm = Alarm {
                id: short_id("alarm"),
                what,
                next_at,
                every_secs,
                when,
            };
            let set = alarm.clone();
            let updated = company::update_agent(db, me, |a| {
                if a.alarms.len() >= 50 {
                    return Err(error(
                        409,
                        "too_many_alarms",
                        "Cancel an alarm first (50 at most)",
                    ));
                }
                a.alarms.push(set.clone());
                Ok(())
            })
            .await?;
            let _ = rt.publish_agents(std::slice::from_ref(&updated)).await;
            Ok(json!({"alarm": alarm, "next": company::when_label(next_at)}))
        }
        "alarm_cancel" => {
            let id = text(args, "id", 64)?;
            if id == company::WAKE {
                return Err(error(
                    403,
                    "wake_is_your_role",
                    "Your wake-up belongs to your role; your boss changes it with `assign`",
                ));
            }
            let updated = company::update_agent(db, me, |a| {
                a.alarms.retain(|al| al.id != id);
                Ok(())
            })
            .await?;
            let _ = rt.publish_agents(std::slice::from_ref(&updated)).await;
            Ok(json!({"cancelled": id}))
        }
        "watch" => {
            let schema = text(args, "schema", 200)?;
            if schema.starts_with("lastcorp/") {
                return Err(error(
                    400,
                    "watch_own_schema",
                    "Watch other apps' data; for the company use mail",
                ));
            }
            // Ask the change list for this schema now, so a schema this app cannot read fails here.
            db.changes(0, Some(&[schema.as_str()]), 1)
                .await
                .map_err(|e| {
                    error(
                        403,
                        "watch_refused",
                        format!("LastDB refused changes for {schema}: {}", e.message),
                    )
                })?;
            let watch = Watch {
                id: short_id("watch"),
                schema,
                hash: optional(args, "hash", 500)?,
                what: text(args, "what", 1000)?,
            };
            let set = watch.clone();
            let updated = company::update_agent(db, me, |a| {
                if a.watches.len() >= 20 {
                    return Err(error(
                        409,
                        "too_many_watches",
                        "Remove a watch first (20 at most)",
                    ));
                }
                a.watches.push(set.clone());
                Ok(())
            })
            .await?;
            let _ = rt.publish_agents(std::slice::from_ref(&updated)).await;
            Ok(json!({"watch": watch}))
        }
        "unwatch" => {
            let id = text(args, "id", 64)?;
            let updated = company::update_agent(db, me, |a| {
                a.watches.retain(|w| w.id != id);
                a.pulls.retain(|p| p.id != id);
                Ok(())
            })
            .await?;
            let _ = rt.publish_agents(std::slice::from_ref(&updated)).await;
            Ok(json!({"removed": id}))
        }
        "secretary" => {
            let interrupt_from = match args.get("interrupt_from") {
                None | Some(Value::Null) => None,
                Some(Value::Array(items)) if items.len() <= 32 => Some(
                    items
                        .iter()
                        .map(|v| v.as_str().map(str::to_string))
                        .collect::<Option<Vec<String>>>()
                        .ok_or_else(|| {
                            error(400, "bad_args", "interrupt_from must list agent ids")
                        })?,
                ),
                Some(_) => {
                    return Err(error(
                        400,
                        "bad_args",
                        "interrupt_from must list at most 32 agent ids",
                    ))
                }
            };
            let max_hold = match optional(args, "max_hold", 20)? {
                None => None,
                Some(raw) => {
                    let (at, _) = company::parse_when(&format!("in {}", raw.trim()))?;
                    Some(at.saturating_sub(now_epoch_secs()).clamp(30, 3600))
                }
            };
            let instructions = optional(args, "instructions", 2000)?;
            let agent = if interrupt_from.is_some() || max_hold.is_some() || instructions.is_some()
            {
                let updated = company::update_agent(db, me, |a| {
                    if let Some(text) = &instructions {
                        a.secretary.instructions = text.trim().to_string();
                    }
                    if let Some(list) = &interrupt_from {
                        a.secretary.interrupt_from = list.clone();
                    }
                    if let Some(secs) = max_hold {
                        a.secretary.max_hold_secs = Some(secs);
                    }
                    Ok(())
                })
                .await?;
                let _ = rt.publish_agents(std::slice::from_ref(&updated)).await;
                updated
            } else {
                agent
            };
            Ok(json!({
                "always_interrupt": "Outside owner-answer turns: the owner, urgent mail from the boss or named senders, alarms and watches. Nonurgent mail from the boss or named senders is sorted by the secretary. While answering the owner, only owner or boss mail can interrupt; other mail, alarms and watches wait without a hold limit.",
                "interrupt_from": agent.secretary.interrupt_from,
                "max_hold_secs": agent.secretary.max_hold(),
                "instructions": agent.secretary.instructions,
                "recent_decisions": rt.decisions(me).await.into_iter().take(10).collect::<Vec<_>>(),
            }))
        }
        "headline" => {
            let line = text(args, "text", 1000)?.trim().to_string();
            // The phone shows it whole or not at all: a longer line is the agent's to shorten.
            if line.is_empty() || line.chars().count() > 90 || line.contains(['\n', '\r']) {
                return Err(company::error(
                    400,
                    "invalid_headline",
                    "A headline is one line of at most 90 characters.",
                ));
            }
            let updated = company::update_agent(db, me, |a| {
                a.headline = line.clone();
                Ok(())
            })
            .await?;
            let _ = rt.publish_agents(std::slice::from_ref(&updated)).await;
            Ok(json!({"headline": line}))
        }
        "rest" => {
            let until = match optional(args, "until", 100)? {
                Some(when) => Some(company::parse_when(&when)?.0),
                None => None,
            };
            let updated = company::update_agent(db, me, |a| {
                a.state = RESTING.into();
                if let Some(at) = until {
                    a.alarms.retain(|al| al.id != "rest");
                    a.alarms.push(Alarm {
                        id: "rest".into(),
                        what: "Your rest is over".into(),
                        next_at: at,
                        every_secs: None,
                        when: company::when_label(at),
                    });
                }
                Ok(())
            })
            .await?;
            let _ = rt.publish_agents(std::slice::from_ref(&updated)).await;
            Ok(
                json!({"state": RESTING, "until": until.map(company::when_label),
                "next": "End your turn now. Mail or an alarm starts your next turn."}),
            )
        }
        "leave" => {
            let result = text(args, "result", 20_000)?;
            if agent.parent.is_none() {
                return Err(error(409, "first_agent_stays", "You are the first agent: the owner talks to you, so you never leave. Report to the owner and rest instead."));
            }
            let result = crate::files::report(db, me, &desk, &result, None).await?;
            rt.left_itself(me).await;
            let to =
                company::present_ancestor(&rt.roster_snapshot().await?, agent.parent.as_deref());
            let parent = (to != company::OWNER).then(|| to.clone());
            let kept = result.clone();
            let left_agent = company::update_agent(db, me, |a| {
                a.state = LEFT.into();
                a.result = Some(kept.clone());
                a.alarms.clear();
                a.watches.clear();
                a.pulls.clear();
                Ok(())
            })
            .await?;
            let mut updated = vec![left_agent];
            crate::work::agents_left(db, &[me.to_string()]);
            let children: Vec<String> = rt
                .roster_snapshot()
                .await?
                .iter()
                .filter(|a| a.parent.as_deref() == Some(me) && a.state != LEFT)
                .map(|a| a.id.clone())
                .collect();
            for child_id in children {
                let new_parent = parent.clone();
                if let Ok(reparented) = company::update_agent(db, &child_id, |a| {
                    a.parent = new_parent.clone();
                    Ok(())
                })
                .await
                {
                    updated.push(reparented);
                }
            }
            let _ = rt.publish_agents(&updated).await;
            company::send(
                db,
                me,
                &to,
                "result",
                &format!("{} finished", agent.name),
                &result,
            )
            .await?;
            // An employee that leaves gives its unfinished cards to its boss.
            board::hand_over(db, &[me.to_string()], me).await?;
            rt.nudge(Some(&to));
            Ok(json!({"state": LEFT, "next": "End your turn now."}))
        }
        "stop" => {
            let id = text(args, "id", 64)?;
            if !is_under(&rt.roster_snapshot().await?, &id, me) {
                return Err(error(
                    403,
                    "not_yours",
                    "You can stop only agents under you; ask their parent",
                ));
            }
            rt.stop(&id, me).await
        }
        "charter" => Ok(
            json!({"charter": company::read_charter(db).await?.map(|(t, _)| t),
            "culture": crate::culture::read(db).await?.text}),
        ),
        "app" => app(rt, args).await,
        "screen_control" => crate::provider_host::screen_control(args.clone())
            .await
            .map_err(|message| error(503, "screen_control", message)),
        "work" => crate::work::look_with_agents(db, &rt.roster_snapshot().await?, me, args).await,
        "claim" => crate::work::claim(db, me, args).await,
        "release" => crate::work::release(db, me, args).await,
        "github_clone" => crate::github::clone(&desk, me, args).await,
        "github_push" => crate::github::push(&desk, args).await,
        "github_open_pr" => {
            let all_agents = rt.roster_snapshot().await?;
            let team: Vec<String> = all_agents
                .iter()
                .filter(|a| a.id == me || is_under(&all_agents, &a.id, me))
                .map(|a| crate::github::pull_mark(&a.id))
                .collect();
            let mut opened = crate::github::open_pr(me, &team, args).await?;
            let repo = opened["repo"].as_str().unwrap_or("").to_string();
            let number = opened["number"].as_u64().unwrap_or(0);
            let what = if opened["held"] == true {
                "the checks of the pull request that you hold as a draft"
            } else if opened["marked_ready"] == true {
                "the checks of the pull request that you marked ready"
            } else if opened["updated"] == true {
                "the checks of the pull request that you updated"
            } else {
                "the checks of the pull request that you opened"
            };
            // The pull request is open in any case; a wait that failed is only said.
            opened["wait"] = match crate::pulls::wait(
                db,
                &all_agents,
                me,
                &repo,
                number,
                crate::pulls::CHECKS,
                what,
            )
            .await
            {
                Ok(wait) => wait,
                Err(e) => json!({"error": e.message, "next": "Set it with github_wait."}),
            };
            Ok(opened)
        }
        "github_wait" => {
            let repo = crate::github::repository(args)?;
            let number = crate::github::number(args)?;
            let until =
                optional(args, "until", 20)?.unwrap_or_else(|| crate::pulls::CHECKS.to_string());
            let what = text(args, "what", 500)?;
            let agents = rt.roster_snapshot().await?;
            crate::pulls::wait(db, &agents, me, &repo, number, &until, &what).await
        }
        "github_pr" => crate::github::pr(&rt.roster_snapshot().await?, me, args).await,
        "github_merge_plan" => crate::github::merge_plan(&rt.roster_snapshot().await?, me, args)
            .await
            .map(merge_steps),
        "github_merge" => crate::github::merge(args).await.map(merge_steps),
        "github_close_pr" => {
            let agents = rt.roster_snapshot().await?;
            let team: Vec<String> = agents
                .iter()
                .filter(|a| a.id == me || is_under(&agents, &a.id, me))
                .map(|a| crate::github::pull_mark(&a.id))
                .collect();
            crate::github::close_pr(me, &team, args).await
        }
        "github_answer_review" => {
            let agents = rt.roster_snapshot().await?;
            let team: Vec<String> = agents
                .iter()
                .filter(|a| a.id == me || is_under(&agents, &a.id, me))
                .map(|a| crate::github::pull_mark(&a.id))
                .collect();
            crate::github::answer_review(me, &team, args).await
        }
        "github_comment" => crate::github::comment(me, args).await,
        "github_read" => crate::github::read(args).await,
        "github_search" => crate::github::search(args).await,
        _ => Err(error(
            404,
            "unknown_tool",
            format!("No tool `{op}`. Tools:\n{GUIDE}"),
        )),
    }
}

/// Say in a merge plan or refusal what the agent itself can do next. Merging happens outside
/// the company, and a pull request that fell behind its base waits there until its own branch
/// is brought up to date.
fn merge_steps(mut reply: Value) -> Value {
    let pr = &reply["snapshot"];
    let next = if pr.is_null() {
        "No agent merges. Call github_merge_plan to see what this pull request still needs from you."
    } else if pr["merged"] == true && pr["installed_here"]["includes_this"] == true {
        "Delivered: it is merged, and snapshot.installed_here is the signed release with this change that this computer already runs. That is the evidence of the release and of the installation. Finish the cards that waited for it and lift the holds that your team set for it; nobody has to authorize or prove it again. If the change is in a phone or desktop program that the same repository builds, installed_here does not cover that program: look with github_read at the jobs of its own workflow run on the base branch, for a commit that has the change. It is delivered when the job and step that upload or publish it ran with success; a run can also succeed with that step skipped."
    } else if pr["merged"] == true {
        "Merged, and snapshot.installed_here does not show it on this computer yet. If the repository is a LastDB app (it has lastdb-app.json), people get the change only with a new version: publishing skips a version that is already listed, and still reports success. Look with github_read whether the version in lastdb-app.json on the base branch was raised after the last release. If it was not, that is yours to do, with no release owner to wait for: open one small pull request that raises the version in every version file, for all the changes merged since."
    } else if pr["state"] == "CLOSED" {
        "Closed without a merge. Find out why before you open another one."
    } else if pr["draft"] == true {
        "Still a draft, which is not merged. snapshot.whose says who finishes it; when it is yours and ready, call github_open_pr for its branch without draft."
    } else {
        match pr["merge_state"].as_str().unwrap_or("") {
            "BEHIND" => "Behind its base branch, so it waits until you update it. If you or an agent under you opened it, updating it is yours to do, also when that agent has left: github_clone fetches, then merge origin/<base> into the branch in your clone and github_push it without force. The checks run again on the new head.",
            "DIRTY" => "Conflicts with its base branch. If you or an agent under you opened it, that is yours to do, also when that agent has left: github_clone fetches, then merge origin/<base> into the branch in your clone, resolve the conflicts and github_push it without force.",
            "CLEAN" => "Up to date, and GitHub reports nothing in the way. Once it is reviewed, the owner or the repository's merge automation merges it outside this company; no agent does. Set one alarm to look again and carry on with other work.",
            "UNKNOWN" | "" => "GitHub is still working out whether it can merge. Look again in a minute.",
            _ => "Not ready: a check or a review is pending or failing. Look in snapshot.checks and snapshot.reviews and fix what is yours.",
        }
    };
    let open = pr["open_review_comments"].as_array().map_or(0, Vec::len);
    let next = if open > 0 && pr["state"] == "OPEN" {
        json!(format!(
            "Review comments that are not resolved: {open}, in snapshot.open_review_comments. {} {next}",
            crate::github::OPEN_THREADS
        ))
    } else {
        json!(next)
    };
    reply["next"] = next;
    reply
}

async fn app(rt: &Runtime, args: &Value) -> Result<Value, LastDbError> {
    let id = text(args, "app", 64)?;
    if id == "lastsecrets" {
        return Err(error(
            403,
            "secrets",
            "This tool does not read secrets; the GitHub tools use the token for you",
        ));
    }
    let argv: Vec<String> = args["args"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if argv.len() > 40 || argv.iter().any(|a| a.len() > 20_000) {
        return Err(error(
            400,
            "invalid_arguments",
            "`args` is a list of at most 40 strings",
        ));
    }
    let dep = crate::deps::installed_dependencies()?
        .into_iter()
        .find(|d| d.app_id == id)
        .ok_or_else(|| {
            error(
                404,
                "app_missing",
                format!("No installed app `{id}` for this company"),
            )
        })?;
    let input = args["stdin"].as_str().map(|s| s.as_bytes().to_vec());
    let out = crate::deps::run_dependency(&dep, &argv, input.as_deref(), 200 * 1024).await?;
    if out.success && id == "brain" {
        rt.own_writes.note(&argv).await;
    }
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let parsed = serde_json::from_str::<Value>(&stdout).unwrap_or(Value::String(stdout));
    Ok(json!({"success": out.success, "output": parsed}))
}
