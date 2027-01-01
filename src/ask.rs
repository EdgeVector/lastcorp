//! Questions to the owner. An agent decides what it can; when only the owner can decide, the
//! runtime itself first looks in Brain and in the company's repositories and shows the agent
//! what it found. Only then does the question go out, with what goes on in the meantime.
use crate::board;
use crate::company::{self, error};
use crate::lastdb::LastDbError;
use crate::shifts::Runtime;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// How long an agent may take to read what the look-up found before it must look again.
const LOOKUP_LIFE: Duration = Duration::from_secs(2 * 60 * 60);

/// What only the owner can decide, by the word an agent uses for it.
const OWNER_DECIDES: [(&str, &str); 7] = [
    ("spend", "spends money"),
    ("public", "is public or reaches people outside"),
    (
        "commitment",
        "is a contract or legal commitment to someone outside the company",
    ),
    (
        "irreversible",
        "cannot be undone, deletes data or changes a live service",
    ),
    ("against_decision", "goes against a decision of the owner"),
    ("goal", "changes what the company aims at"),
    (STEP, "is a step that only you can do"),
];

/// Not a decision: something the owner has to do before the work can go on.
const STEP: &str = "step";

/// What agents asked the owner about although it is theirs, said where a question starts.
const OWN_WORK: &str = "Your team's own pull requests, branches, cards and helpers never need the owner: update, close and replace them yourself. Closing a pull request with `github_close_pr` keeps its branch and can be undone.";

struct Lookup {
    agent: String,
    question: String,
    found: usize,
    problems: Vec<String>,
    at: Instant,
}

/// Look-ups that wait for their question, by id. A restart drops them: the agent looks again.
#[derive(Default)]
pub struct Lookups(Mutex<HashMap<String, Lookup>>);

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

async fn brain(phrase: &str) -> Result<Option<Vec<Value>>, String> {
    let dep = crate::deps::installed_dependencies()
        .map_err(|e| e.message)?
        .into_iter()
        .find(|d| d.app_id == "brain");
    let Some(dep) = dep else { return Ok(None) };
    let args = ["ask", phrase, "--json", "-n", "6"].map(str::to_string);
    let out = crate::deps::run_dependency(&dep, &args, None, 200 * 1024)
        .await
        .map_err(|e| e.message)?;
    if !out.success {
        return Err("Brain refused the search".into());
    }
    let reply: Value =
        serde_json::from_slice(&out.stdout).map_err(|_| "Brain sent no readable answer")?;
    let hits = reply
        .as_array()
        .or_else(|| reply["results"].as_array())
        .or_else(|| reply["items"].as_array())
        .ok_or("Brain sent an answer in an unknown form")?;
    Ok(Some(
        hits.iter()
            .map(|h| json!({"brain": h["slug"], "type": h["type"], "title": h["title"]}))
            .collect(),
    ))
}

/// `ask_owner {question, needs, recommendation, meanwhile, search}` looks first and sends
/// nothing; the same call with `lookup` and `checked` sends the question.
pub async fn ask_owner(
    rt: &Runtime,
    me: &str,
    desk: &std::path::Path,
    args: &Value,
) -> Result<Value, LastDbError> {
    let question = text(args, "question", 1500)?;
    let recommendation = text(args, "recommendation", 1500)?;
    let meanwhile = text(args, "meanwhile", 1000)?;
    let needs = args["needs"].as_str().unwrap_or("").trim();
    let Some((_, why)) = OWNER_DECIDES.iter().find(|(word, _)| *word == needs) else {
        let list: Vec<String> = OWNER_DECIDES
            .iter()
            .map(|(word, what)| format!("{word} ({what})"))
            .collect();
        return Err(error(
            400,
            "yours_to_decide",
            format!("`needs` says why this needs the owner: {}. If none fits, decide it yourself, record the decision as yours and go on. {OWN_WORK}", list.join(", ")),
        ));
    };
    let step = needs == STEP;
    if step && args["card"].as_str().unwrap_or("").trim().is_empty() {
        return Err(error(
            400,
            "step_needs_card",
            "A step for the owner needs `card`: the work that waits for it. The card stays under \"Needs you\" on the owner's page until the step is done. Add one with `card` if there is none.",
        ));
    }
    let mut lookups = rt.lookups.0.lock().await;
    lookups.retain(|_, l| l.at.elapsed() < LOOKUP_LIFE);
    if let Some(id) = args["lookup"].as_str() {
        let known = lookups
            .get(id)
            .is_some_and(|l| l.agent == me && l.question == question);
        if !known {
            return Err(error(
                409,
                "lookup_unknown",
                "This look-up is not for this question or is too old. Call ask_owner without `lookup` to look again.",
            ));
        }
        let checked = text(args, "checked", 3000)?;
        let card = args["card"].as_str().map(str::trim).unwrap_or("");
        let agents = rt.roster_snapshot().await?;
        let asker = agents
            .iter()
            .find(|a| a.id == me)
            .ok_or_else(|| error(404, "agent_not_found", "The asking agent is not here"))?;
        if !card.is_empty() {
            board::check_may_ask(&board::get(&rt.db, card).await?, asker)?;
        }
        let lookup = lookups.remove(id).expect("checked above");
        drop(lookups);
        let mut body = if step {
            format!(
                "{question}\n\nHow: {recommendation}\n\nUntil it is done: {meanwhile}\n\nWhat I checked: {checked}"
            )
        } else {
            format!(
                "{question}\n\nWhy I need you: it {why}.\n\nI recommend: {recommendation}\n\nUntil you answer: {meanwhile}\n\nWhat I checked: {checked}"
            )
        };
        if lookup.found == 0 {
            body.push_str("\n\nThe search in Brain and the code found nothing on this.");
        }
        if !lookup.problems.is_empty() {
            body.push_str(&format!(
                "\n\nThe search was not complete: {}.",
                lookup.problems.join("; ")
            ));
        }
        let body = crate::files::report(&rt.db, me, desk, &body, None).await?;
        let subject: String = question.chars().take(120).collect();
        let subject = format!(
            "{}: {subject}",
            if step { "To do for you" } else { "Question" }
        );
        let need: String = question.chars().take(600).collect();
        let mut sent = String::new();
        let mut question = || {
            let (id, mail) =
                company::mail_write(me, company::OWNER, "message", &subject, &body, "")?;
            sent = id;
            Ok::<_, LastDbError>(vec![mail])
        };
        if card.is_empty() {
            rt.db.write_list(question()?).await?;
        } else {
            // The question and the card that waits for its answer: both or neither.
            board::update(&rt.db, card, |c| {
                board::check_may_ask(c, asker)?;
                c.move_to(board::WAITING);
                c.waiting_on = company::OWNER.into();
                c.set_need(&need);
                question()
            })
            .await?;
        }
        rt.wrote_owner(me).await;
        rt.nudge(Some(company::OWNER));
        if step {
            return Ok(
                json!({"sent": sent, "to": company::OWNER, "next": "Go on with everything that does not need this step. The card waits for `owner` until the step is done: an answer such as \"ok\" or \"sure\" does not end the wait. When the owner says it is done, or you can see that it is, check it yourself and move the card."}),
            );
        }
        return Ok(
            json!({"sent": sent, "to": company::OWNER, "next": "Go on with everything that does not need this answer. Nobody goes on a break because of it. If the owner answers with a question, explain it and leave the card waiting for `owner`: only a decision ends the wait. Pass the decision on to the employee who has the card."}),
        );
    }
    drop(lookups);

    let phrases: Vec<String> = args["search"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty() && s.len() <= 200)
                .collect()
        })
        .unwrap_or_default();
    if !(2..=4).contains(&phrases.len()) {
        return Err(error(
            400,
            "invalid_arguments",
            "`search` needs 2 to 4 short phrases of two to four words for the subject, each in other words, as someone who built or decided it would have written it",
        ));
    }
    let mut found: Vec<Value> = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    for phrase in &phrases {
        let (records, code) = tokio::join!(brain(phrase), crate::github::search_code(phrase));
        match records {
            Ok(Some(hits)) => found.extend(hits),
            Ok(None) => problems.push("Brain is not installed".into()),
            Err(e) => problems.push(format!("Brain: {e}")),
        }
        match code {
            Ok(hits) => found.extend(hits),
            Err(e) => problems.push(format!("code search: {}", e.message)),
        }
    }
    let mut seen = std::collections::HashSet::new();
    found.retain(|h| {
        seen.insert(format!(
            "{}{}{}",
            h["brain"].as_str().unwrap_or(""),
            h["repo"].as_str().unwrap_or(""),
            h["path"].as_str().unwrap_or("")
        ))
    });
    problems.sort();
    problems.dedup();
    let id = format!("look-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    rt.lookups.0.lock().await.insert(
        id.clone(),
        Lookup {
            agent: me.to_string(),
            question,
            found: found.len(),
            problems: problems.clone(),
            at: Instant::now(),
        },
    );
    Ok(json!({
        "sent": false,
        "yours": OWN_WORK,
        "lookup": id,
        "found": found,
        "problems": problems,
        "next": "Nothing was sent. If `problems` names something that passes, look again in a minute. Read what fits: Brain records with `app` brain [\"get\", \"<slug>\"], files with `github_read` repos/<repo>/contents/<path>. What is built or documented there is decided: if it answers the question, act on it, save it in Brain if it is missing there, and do not ask. If a part is still open, call ask_owner again with only that part: a changed question needs a new look-up. To send this question as it is, repeat the call with `lookup` and `checked`: what you read and why it does not settle this. Add `card` when work waits for the answer: a question without a card is on no board, and is easily lost once the owner has read it.",
    }))
}
