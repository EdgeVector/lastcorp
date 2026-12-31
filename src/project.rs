//! Projects. A project is an outcome that can be reached, and one employee drives it. It sits
//! between the employee's responsibilities, which last, and the cards on its board, which are
//! single pieces of work; a card may name the project it is part of.
//!
//! The driver works on it and submits it with the result. Then its supervisor, the nearest boss
//! who is here, or the owner for the first agent, says that it is complete or sends it back.
//! A driver never completes its own project. It may change and drop the ones it started itself;
//! what someone else gave it, only the supervisor changes or drops. Every such step is one write
//! together with the mail that wakes the other side.
use crate::board::{self, first_line, present_boss, DETAIL, LINE, RESULT};
use crate::board_store::commit;
use crate::company::{self, error, Agent, LEFT, OWNER};
use crate::lastdb::{mutation, LastDbClient, LastDbError, StoredRecord};
use crate::schemas::SCHEMA_PROJECT;
use crate::time_util::{format_rfc3339_millis, now_epoch_ms, parse_rfc3339_millis};
use lastdb_app_client::WriteItem;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const ACTIVE: &str = "active";
pub const REVIEW: &str = "review";
pub const COMPLETE: &str = "complete";
pub const DROPPED: &str = "dropped";

/// Finished projects that one employee's list shows, and that the page of all boards reads.
pub const DONE_SHOWN: usize = 20;
const DONE_ALL: usize = 200;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Project {
    pub project_id: String,
    pub driver: String,
    pub state: String,
    /// Who has to review it now; empty in every other state.
    pub reviewer: String,
    pub title: String,
    pub done_when: String,
    pub detail: String,
    pub result: String,
    pub link: String,
    /// The last review: who, and what they said.
    pub reviewed_by: String,
    pub review_note: String,
    pub created_by: String,
    /// When an open card was last tied to it. Every such card writes the project too, so that
    /// a submission which did not see the card is refused.
    pub cards_at: String,
    pub created_at: String,
    pub moved_at: String,
}

impl Project {
    pub fn new(driver: &str, by: &str, title: &str, done_when: &str, detail: &str) -> Self {
        let now = format_rfc3339_millis(now_epoch_ms());
        Self {
            project_id: format!("p-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
            driver: driver.into(),
            state: ACTIVE.into(),
            reviewer: String::new(),
            title: title.into(),
            done_when: done_when.into(),
            detail: detail.into(),
            result: String::new(),
            link: String::new(),
            reviewed_by: String::new(),
            review_note: String::new(),
            created_by: by.into(),
            cards_at: now.clone(),
            created_at: now.clone(),
            moved_at: now,
        }
    }

    pub fn is_open(&self) -> bool {
        self.state == ACTIVE || self.state == REVIEW
    }

    /// `reviewer` belongs to review only.
    fn move_to(&mut self, state: &str, reviewer: &str) {
        self.state = state.into();
        self.reviewer = reviewer.into();
        self.moved_at = format_rfc3339_millis(now_epoch_ms());
    }

    fn record(&self) -> Result<mutation::Fields, LastDbError> {
        mutation::object(
            serde_json::to_value(self)
                .map_err(|_| error(500, "project_encode", "Cannot encode the project"))?,
        )
    }
}

pub fn project_from(row: &StoredRecord) -> Result<Project, LastDbError> {
    serde_json::from_value(row.record.clone())
        .map_err(|_| error(500, "project_invalid", "A project record is invalid"))
}

async fn read(db: &LastDbClient, id: &str) -> Result<(Project, String), LastDbError> {
    let row = db
        .boards()
        .await?
        .read_one(SCHEMA_PROJECT, id, None)
        .await?
        .ok_or_else(|| error(404, "project_not_found", format!("No project {id}")))?;
    Ok((project_from(&row)?, row.revision))
}

/// The write that goes with a card of `board` that becomes an open card of project `id`. It
/// holds only while the project is active and `board` drives it.
pub async fn tie_card(db: &LastDbClient, id: &str, board: &str) -> Result<WriteItem, LastDbError> {
    let (mut p, revision) = read(db, id).await?;
    if p.driver != board || p.state != ACTIVE {
        return Err(error(
            409,
            "not_on_that_project",
            format!("{id} is not an active project of {board}"),
        ));
    }
    p.cards_at = format_rfc3339_millis(now_epoch_ms());
    Ok(mutation::replace(
        SCHEMA_PROJECT,
        mutation::key(id),
        p.record()?,
        &revision,
    ))
}

/// A finished card can still become part of a project of the same employee, but not when it was
/// finished before the project started: `board::finished_of` reads back to that start.
pub async fn check_finished_in(db: &LastDbClient, card: &board::Card) -> Result<(), LastDbError> {
    let (p, _) = read(db, &card.project).await?;
    let at = |text: &str| parse_rfc3339_millis(text).unwrap_or_default();
    if p.driver == card.board && at(&card.moved_at) >= at(&p.created_at) {
        return Ok(());
    }
    Err(error(
        409,
        "not_on_that_project",
        format!(
            "{} was finished before {} started, or is not on its driver's board; name it in the project's result instead",
            card.card_id, card.project
        ),
    ))
}

fn busy(id: &str) -> LastDbError {
    error(
        409,
        "project_busy",
        format!("Project {id} kept changing; try again"),
    )
}

/// Read, change and write one project, again when it changed meanwhile. `change` returns the
/// mail that belongs to the change: LastDB takes both or none.
async fn update<F>(db: &LastDbClient, id: &str, mut change: F) -> Result<Project, LastDbError>
where
    F: FnMut(&mut Project) -> Result<Vec<WriteItem>, LastDbError>,
{
    for _ in 0..6 {
        let (mut project, revision) = read(db, id).await?;
        let mail = change(&mut project)?;
        let write = mutation::replace(
            SCHEMA_PROJECT,
            mutation::key(id),
            project.record()?,
            &revision,
        );
        match commit(db, vec![write], mail).await {
            Ok(_) => return Ok(project),
            Err(e) if e.is_conflict() => {
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            }
            Err(e) => return Err(e),
        }
    }
    Err(busy(id))
}

/// Who reviews the projects of `driver`: the nearest boss who is here, else the owner.
fn supervisor<'a>(agents: &'a [Agent], driver: &str) -> &'a str {
    agents
        .iter()
        .find(|a| a.id == driver)
        .and_then(|a| present_boss(agents, a))
        .unwrap_or(OWNER)
}

fn mail(from: &str, to: &str, subject: &str, body: &str) -> Result<WriteItem, LastDbError> {
    Ok(company::mail_write(from, to, "message", subject, body, "")?.1)
}

/// Start a project: an employee for itself, or its supervisor for it, who gets mail.
pub async fn add(db: &LastDbClient, by: &str, project: Project) -> Result<Project, LastDbError> {
    let agents = company::list_agents(db).await?;
    let to = &project.driver;
    let driver = agents
        .iter()
        .find(|a| a.id == *to && a.is_employee() && a.state != LEFT)
        .ok_or_else(|| {
            error(
                404,
                "no_such_driver",
                format!("{to} is not an employee who is here"),
            )
        })?;
    if by != driver.id && by != supervisor(&agents, &driver.id) {
        return Err(error(
            403,
            "not_the_supervisor",
            format!(
                "Only {} or its supervisor starts a project for it; suggest it by mail",
                driver.id
            ),
        ));
    }
    let writes = vec![mutation::create(
        SCHEMA_PROJECT,
        mutation::key(&project.project_id),
        project.record()?,
    )];
    let mut told = Vec::new();
    if by != driver.id {
        let mut body = format!(
            "{}\n\nIt is project {} on your list: you drive it. Done when: {}",
            project.title, project.project_id, project.done_when
        );
        if !project.detail.is_empty() {
            body.push_str(&format!("\n\nDetail: {}", project.detail));
        }
        let subject = format!("New project: {}", project.title);
        told.push(mail(by, &driver.id, &subject, &body)?);
    }
    commit(db, writes, told).await?;
    Ok(project)
}

/// What `project_update` may change.
#[derive(Default)]
pub struct Change {
    pub title: Option<String>,
    pub done_when: Option<String>,
    pub detail: Option<String>,
    pub link: Option<String>,
}

/// The supervisor changes an active project, and the driver one that it started itself. A driver
/// whose project someone else changed gets mail in the same write.
pub async fn edit(
    db: &LastDbClient,
    me: &str,
    id: &str,
    change: &Change,
) -> Result<Project, LastDbError> {
    let agents = company::list_agents(db).await?;
    update(db, id, |p| {
        let boss = supervisor(&agents, &p.driver);
        if me != p.driver && me != boss {
            return Err(not_yours(p));
        }
        if p.state != ACTIVE {
            return Err(wrong_state(p, "Only an active project changes"));
        }
        if me != boss && p.created_by != me {
            return Err(error(
                403,
                "given_project",
                "Someone else gave you this project, so only your supervisor changes it; ask them",
            ));
        }
        let mut changed = String::new();
        for (name, field, new) in [
            ("Title", &mut p.title, &change.title),
            ("Done when", &mut p.done_when, &change.done_when),
            ("Detail", &mut p.detail, &change.detail),
            ("Link", &mut p.link, &change.link),
        ] {
            if let Some(new) = new.as_ref().filter(|new| *new != field) {
                *field = new.clone();
                changed.push_str(&format!("{name}: {new}\n\n"));
            }
        }
        if me == p.driver || changed.is_empty() {
            return Ok(Vec::new());
        }
        // The driver may rest, or work from the old text.
        let subject = format!("Your project changed: {}", p.title);
        let body = format!("{changed}(project {id})");
        Ok(vec![mail(me, &p.driver, &subject, &body)?])
    })
    .await
}

fn not_yours(p: &Project) -> LastDbError {
    error(
        403,
        "not_your_project",
        format!(
            "{} is driven by {}; write to them instead",
            p.project_id, p.driver
        ),
    )
}

fn wrong_state(p: &Project, why: &str) -> LastDbError {
    error(
        409,
        "project_state",
        format!("{why}; {} is {}", p.project_id, p.state),
    )
}

/// The driver says that the project is done. Its supervisor gets it for review.
pub async fn submit(
    db: &LastDbClient,
    me: &str,
    id: &str,
    result: &str,
    link: Option<&str>,
) -> Result<Project, LastDbError> {
    let agents = company::list_agents(db).await?;
    let reviewer = supervisor(&agents, me);
    for _ in 0..6 {
        // The project first, then its cards: a card that is tied after this read changes the
        // project, and the write below is refused.
        let (mut p, revision) = read(db, id).await?;
        if p.driver != me {
            return Err(not_yours(&p));
        }
        if p.state != ACTIVE {
            return Err(wrong_state(&p, "Only an active project can be submitted"));
        }
        let open: Vec<String> = board::open_cards(db, me)
            .await?
            .into_iter()
            .filter(|c| c.project == id)
            .map(|c| c.card_id)
            .collect();
        if !open.is_empty() {
            return Err(error(
                409,
                "open_cards",
                format!("Finish or drop its open cards first: {}", open.join(", ")),
            ));
        }
        p.result = result.into();
        if let Some(link) = link {
            p.link = link.into();
        }
        p.move_to(REVIEW, reviewer);
        let mut body = format!("Done when: {}\n\nResult: {}", p.done_when, p.result);
        if !p.link.is_empty() {
            body.push_str(&format!("\n\nLink: {}", p.link));
        }
        body.push_str(&if reviewer == OWNER {
            "\n\nAccept it or send it back on the Work page.".to_string()
        } else {
            format!("\n\nCheck it against \"done when\" yourself, then use project_review on {id}: complete, or back with what is missing.")
        });
        let subject = format!("For your review: {}", p.title);
        let told = vec![mail(me, reviewer, &subject, &body)?];
        let write = mutation::replace(SCHEMA_PROJECT, mutation::key(id), p.record()?, &revision);
        match commit(db, vec![write], told).await {
            Ok(_) => return Ok(p),
            Err(e) if e.is_conflict() => {
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            }
            Err(e) => return Err(e),
        }
    }
    Err(busy(id))
}

/// What a supervisor decides.
#[derive(Clone, Copy, PartialEq)]
pub enum Decision {
    Complete,
    Back,
    Drop,
}

impl Decision {
    pub fn parse(raw: &str) -> Result<Self, LastDbError> {
        match raw {
            "complete" => Ok(Self::Complete),
            "back" => Ok(Self::Back),
            "drop" => Ok(Self::Drop),
            _ => Err(error(
                400,
                "invalid_arguments",
                "the decision is complete, back or drop",
            )),
        }
    }
}

/// The supervisor decides on a submitted project, or drops an open one. The driver gets mail.
/// A driver drops an active project that it started itself, and the supervisor gets mail.
pub async fn review(
    db: &LastDbClient,
    by: &str,
    id: &str,
    decision: Decision,
    why: &str,
) -> Result<Project, LastDbError> {
    let agents = company::list_agents(db).await?;
    let here = |id: &str| agents.iter().any(|a| a.id == id && a.state != LEFT);
    update(db, id, |p| {
        let decides = if p.state == REVIEW {
            p.reviewer.clone()
        } else {
            supervisor(&agents, &p.driver).to_string()
        };
        let own = by == p.driver && p.created_by == by;
        if own && p.state == ACTIVE && decision == Decision::Drop && by != decides {
            p.move_to(DROPPED, "");
            p.reviewed_by = by.into();
            p.review_note = why.into();
            let subject = format!("Dropped: {}", p.title);
            let body = format!("{why}\n\n(project {id}, which I started myself)");
            return Ok(vec![mail(by, &decides, &subject, &body)?]);
        }
        if by != decides {
            return Err(error(
                403,
                "not_the_supervisor",
                format!("{decides} decides on {id}, not you"),
            ));
        }
        match decision {
            Decision::Drop if !p.is_open() => {
                return Err(wrong_state(p, "Only an open project can be dropped"))
            }
            Decision::Complete | Decision::Back if p.state != REVIEW => {
                return Err(wrong_state(
                    p,
                    "The driver has not submitted it, so there is nothing to review",
                ))
            }
            _ => {}
        }
        let driver = p.driver.clone();
        let (state, subject) = match decision {
            Decision::Complete => (COMPLETE, "Complete"),
            Decision::Back => (ACTIVE, "Not complete yet"),
            Decision::Drop => (DROPPED, "Dropped"),
        };
        p.move_to(state, "");
        p.reviewed_by = by.into();
        p.review_note = why.into();
        // A boss that took over a submitted project from an employee who left is both.
        if !here(&driver) || driver == by {
            return Ok(Vec::new());
        }
        let subject = format!("{subject}: {}", p.title);
        let body = format!("{why}\n\n(project {id})");
        Ok(vec![mail(by, &driver, &subject, &body)?])
    })
    .await
}

async fn projects(
    db: &LastDbClient,
    via: &str,
    reads: &[(&str, Option<&str>, Option<usize>)],
) -> Result<Vec<Project>, LastDbError> {
    db.boards()
        .await?
        .read_all_via(SCHEMA_PROJECT, via, reads)
        .await?
        .iter()
        .map(project_from)
        .collect()
}

/// The open projects of one driver, submitted ones first, then its newest `done` finished ones.
pub async fn one(db: &LastDbClient, id: &str, done: usize) -> Result<Vec<Project>, LastDbError> {
    let mut reads = vec![(id, Some(REVIEW), None), (id, Some(ACTIVE), None)];
    if done > 0 {
        reads.push((id, Some(COMPLETE), Some(done)));
        reads.push((id, Some(DROPPED), Some(done)));
    }
    projects(db, "driver", &reads).await
}

/// Only open projects contribute to the sidebar counts.
pub async fn open(db: &LastDbClient) -> Result<Vec<Project>, LastDbError> {
    projects(db, "state", &[(REVIEW, None, None), (ACTIVE, None, None)]).await
}

/// Every open project of the company, then the newest finished ones.
pub async fn all(db: &LastDbClient) -> Result<Vec<Project>, LastDbError> {
    let reads = [
        (REVIEW, None, None),
        (ACTIVE, None, None),
        (COMPLETE, None, Some(DONE_ALL)),
        (DROPPED, None, Some(DONE_ALL)),
    ];
    projects(db, "state", &reads).await
}

/// The projects that `whom` has to review.
pub async fn to_review(db: &LastDbClient, whom: &str) -> Result<Vec<Project>, LastDbError> {
    projects(db, "reviewer", &[(whom, None, None)]).await
}

/// `agent` left. Its open projects go to `boss`, and so do the reviews that waited for it. A
/// submitted project stays in review with the same reviewer: the work was the other agent's.
/// A `boss` who did not stop the agent gets mail in the same write as each project.
pub async fn hand_over(
    db: &LastDbClient,
    agent: &Agent,
    boss: &str,
    tell: bool,
) -> Result<Vec<String>, LastDbError> {
    let mut moved = Vec::new();
    let mut open = one(db, &agent.id, 0).await?;
    open.extend(to_review(db, &agent.id).await?);
    for p in open {
        let mut touched = false;
        update(db, &p.project_id, |p| {
            touched = true;
            let what = if p.is_open() && p.driver == agent.id {
                p.driver = boss.into();
                if p.created_by == agent.id {
                    p.created_by = boss.into();
                }
                if p.state == REVIEW && p.reviewer == boss {
                    "It was submitted to you: decide with project_review. If it is not complete, you drive it"
                } else {
                    "You drive it now"
                }
            } else if p.state == REVIEW && p.reviewer == agent.id {
                p.reviewer = boss.into();
                "You review it now: project_review"
            } else {
                touched = false;
                return Ok(Vec::new());
            };
            if !tell {
                return Ok(Vec::new());
            }
            let subject = format!("From {}, who left: {}", agent.name, p.title);
            let body = format!(
                "{what}: project {}. Done when: {}",
                p.project_id, p.done_when
            );
            Ok(vec![mail(&agent.id, boss, &subject, &body)?])
        })
        .await?;
        if touched {
            moved.push(p.project_id);
        }
    }
    Ok(moved)
}

fn by_name(who: &str) -> &str {
    match who {
        OWNER => "the owner",
        other => other,
    }
}

/// A project on one line: for an agent's turn and for the terminal.
pub fn line(p: &Project) -> String {
    let mut out = format!("{} [{}] {}", p.project_id, p.state, p.title);
    match p.state.as_str() {
        REVIEW => out.push_str(&format!("; {} reviews it", by_name(&p.reviewer))),
        ACTIVE => {
            out.push_str(&format!("; done when: {}", first_line(&p.done_when, 200)));
            if !p.review_note.is_empty() {
                out.push_str(&format!(
                    "; sent back by {}: {}",
                    by_name(&p.reviewed_by),
                    first_line(&p.review_note, 200)
                ));
            }
        }
        COMPLETE => out.push_str(&format!("; result: {}", first_line(&p.result, 160))),
        _ => out.push_str(&format!("; why: {}", first_line(&p.review_note, 160))),
    }
    out
}

/// The part of an employee's turn about its projects and about what it has to review.
pub async fn prompt(db: &LastDbClient, agent: &Agent) -> String {
    const LINES: usize = 20;
    if !agent.is_employee() {
        return String::new();
    }
    let read = async {
        Ok::<_, LastDbError>((
            one(db, &agent.id, 0).await?,
            to_review(db, &agent.id).await?,
            board::open_cards(db, &agent.id).await?,
        ))
    };
    let (mine, review, cards) = match read.await {
        Ok(found) => found,
        Err(e) => {
            return format!(
                "# Your projects\n(they could not be read: {}; call `projects` before you start one)\n\n",
                e.message
            )
        }
    };
    let mut out = String::from("# Your projects\n");
    if mine.is_empty() {
        out.push_str("(none; when your work aims at an outcome that takes several cards, start one with `project`)\n");
    }
    for p in mine.iter().take(LINES) {
        out.push_str(&format!("- {}", line(p)));
        if p.state == ACTIVE {
            match cards.iter().filter(|c| c.project == p.project_id).count() {
                0 => out.push_str("; NO OPEN CARD: add what is missing, or submit it"),
                n => out.push_str(&format!("; open cards: {n}")),
            }
        }
        out.push('\n');
    }
    if mine.len() > LINES {
        out.push_str(&format!(
            "- and {} more: call `projects`\n",
            mine.len() - LINES
        ));
    }
    if !review.is_empty() {
        out.push_str("Waiting for your review, with `project_review`:\n");
        for p in review.iter().take(LINES) {
            out.push_str(&format!(
                "- {} from {}: {}; done when: {}; result: {}\n",
                p.project_id,
                p.driver,
                p.title,
                first_line(&p.done_when, 200),
                first_line(&p.result, 300)
            ));
        }
    }
    out.push('\n');
    out
}

/// The texts of a new project from a tool call or the page, checked.
pub fn checked(
    driver: &str,
    by: &str,
    title: &str,
    done_when: &str,
    detail: &str,
) -> Result<Project, LastDbError> {
    if done_when.is_empty() || done_when.len() > LINE || detail.len() > DETAIL {
        return Err(error(
            400,
            "invalid_arguments",
            format!("`done_when` needs 1-{LINE} bytes, `detail` at most {DETAIL}"),
        ));
    }
    Ok(Project::new(
        driver,
        by,
        &board::title(title)?,
        done_when,
        detail,
    ))
}

/// A reason for a decision, checked.
pub fn reason(raw: &str) -> Result<&str, LastDbError> {
    let why = raw.trim();
    if why.is_empty() || why.len() > RESULT {
        return Err(error(
            400,
            "invalid_arguments",
            format!("Say why, in 1-{RESULT} bytes"),
        ));
    }
    Ok(why)
}

pub fn views(projects: &[Project]) -> Vec<Value> {
    projects.iter().map(|p| json!(p)).collect()
}

/// As `views`, and how many cards of each project are finished. `cards` are the drivers' cards.
pub fn views_with_progress(projects: &[Project], cards: &[board::Card]) -> Vec<Value> {
    let mut views = views(projects);
    for (v, p) in views.iter_mut().zip(projects) {
        let done = |c: &&board::Card| c.project == p.project_id && !c.is_open();
        v["cards_done"] = json!(cards.iter().filter(done).count());
    }
    views
}
