//! The boards. Every employee has one, and the employee's id is the board: nothing is created
//! or deleted for it. A card is one `lastcorp/Card` record, addressed by its own id, so a move
//! or a handover keeps every link to it.
//!
//! Only the employee moves, finishes and drops its cards. Another employee, or the owner, asks:
//! the card lands in Next and the mail that wakes the employee goes in the same write. A worker
//! has no board. It works on one card of its employee, named by `card` in the worker's agent
//! record; the card itself does not list its workers. What the workers do for a card is worked
//! out from the agents whenever a board is read, and never stored.
use crate::board_store::commit;
use crate::company::{self, error, Agent, LEFT, OWNER, RESTING};
use crate::lastdb::{mutation, LastDbClient, LastDbError, StoredRecord};
use crate::project::Project;
use crate::schemas::{SCHEMA_CARD, SCHEMA_PROJECT};
use crate::time_util::{format_rfc3339_millis, now_epoch_ms, parse_rfc3339_millis};
use lastdb_app_client::WriteItem;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const NEXT: &str = "next";
pub const DOING: &str = "doing";
pub const WAITING: &str = "waiting";
pub const DONE: &str = "done";
/// The columns with unfinished work, in the order an employee goes through them.
const OPEN: [&str; 3] = [DOING, WAITING, NEXT];

/// Finished cards that a board shows.
pub const DONE_SHOWN: usize = 20;
/// Finished cards of the whole company that the page of all boards reads.
pub const DONE_ALL: usize = 200;

/// The most characters of a title, and the most bytes of the other texts.
pub const TITLE: usize = 120;
pub const LINE: usize = 500;
/// The most characters of what a card waits for: every list shows it whole.
pub const WAITS_FOR: usize = 100;
pub const RESULT: usize = 2_000;
pub const DETAIL: usize = 8_000;
/// Starts the line in `detail` that says what the owner is asked for. The page knows it too.
const NEED: &str = "Needed from the owner: ";

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Card {
    pub card_id: String,
    pub board: String,
    pub state: String,
    /// What a waiting card waits for. It names who or what ends the wait: see `names_an_end`.
    pub waiting_on: String,
    pub title: String,
    /// The responsibility it serves.
    pub serves: String,
    /// What will prove that it is done.
    pub done_when: String,
    pub detail: String,
    pub result: String,
    pub link: String,
    /// Who asked for it, when that was not the employee itself.
    pub asked_by: String,
    /// The project of the same employee that it is part of.
    #[serde(default)]
    pub project: String,
    pub created_at: String,
    pub moved_at: String,
}

impl Card {
    pub fn new(board: &str, title: &str) -> Self {
        let now = format_rfc3339_millis(now_epoch_ms());
        Self {
            card_id: format!("c-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
            board: board.into(),
            state: NEXT.into(),
            waiting_on: String::new(),
            title: title.into(),
            serves: String::new(),
            done_when: String::new(),
            detail: String::new(),
            result: String::new(),
            link: String::new(),
            asked_by: String::new(),
            project: String::new(),
            created_at: now.clone(),
            moved_at: now,
        }
    }

    pub fn is_open(&self) -> bool {
        self.state != DONE
    }

    /// Put the card in a column. `waiting_on` belongs to Waiting only.
    pub fn move_to(&mut self, state: &str) {
        if self.state != state {
            self.state = state.into();
            self.moved_at = format_rfc3339_millis(now_epoch_ms());
        }
        if state != WAITING {
            self.waiting_on.clear();
        }
        self.keep_need();
    }

    /// Put what the owner is asked for at the start of `detail`, where "Needs you" shows it.
    pub fn set_need(&mut self, need: &str) {
        self.drop_need();
        let need = need.split_whitespace().collect::<Vec<_>>().join(" ");
        self.detail = format!("{NEED}{need}\n\n{}", self.detail)
            .trim_end()
            .to_string();
    }

    /// The line says what the owner is asked for now: it goes when the card no longer waits
    /// for the owner.
    pub fn keep_need(&mut self) {
        if self.state != WAITING || self.waiting_on.trim() != OWNER {
            self.drop_need();
        }
    }

    /// The first line of `detail`, when it says what the owner is asked for.
    pub fn need(&self) -> Option<&str> {
        self.detail.strip_prefix(NEED)?.lines().next()
    }

    fn drop_need(&mut self) {
        if self.detail.starts_with(NEED) {
            self.detail = self
                .detail
                .split_once("\n\n")
                .map(|(_, rest)| rest.to_string())
                .unwrap_or_default();
        }
    }

    fn record(&self) -> Result<mutation::Fields, LastDbError> {
        mutation::object(
            serde_json::to_value(self)
                .map_err(|_| error(500, "card_encode", "Cannot encode the card"))?,
        )
    }

    pub fn create(&self) -> Result<WriteItem, LastDbError> {
        Ok(mutation::create(
            SCHEMA_CARD,
            mutation::key(&self.card_id),
            self.record()?,
        ))
    }
}

fn card_from(row: &StoredRecord) -> Result<Card, LastDbError> {
    serde_json::from_value(row.record.clone())
        .map_err(|_| error(500, "card_invalid", "A card record is invalid"))
}

/// A title is one line, so that every list can show it whole.
pub fn title(raw: &str) -> Result<String, LastDbError> {
    let title = raw.trim();
    if title.is_empty() || title.chars().count() > TITLE || title.contains(char::is_control) {
        return Err(error(
            400,
            "invalid_arguments",
            format!("`title` needs 1-{TITLE} characters on one line"),
        ));
    }
    Ok(title.to_string())
}

async fn read(db: &LastDbClient, id: &str) -> Result<(Card, String), LastDbError> {
    let row = db
        .boards()
        .await?
        .read_one(SCHEMA_CARD, id, None)
        .await?
        .ok_or_else(|| error(404, "card_not_found", format!("No card {id}")))?;
    Ok((card_from(&row)?, row.revision))
}

pub async fn get(db: &LastDbClient, id: &str) -> Result<Card, LastDbError> {
    Ok(read(db, id).await?.0)
}

/// Only the employee whose board it is changes a card.
pub fn check_mine(card: &Card, me: &str) -> Result<(), LastDbError> {
    if card.board == me {
        return Ok(());
    }
    Err(error(
        403,
        "not_your_card",
        format!(
            "{} is on the board of {}; write to them instead",
            card.card_id, card.board
        ),
    ))
}

/// Whether a card on another board stands still until `agent` does something: `waiting_on`
/// names it, by id or by its full name, with or without other words.
fn waits_for(card: &Card, agent: &Agent) -> bool {
    card.state == WAITING
        && card.board != agent.id
        && card.waiting_on.trim() != OWNER
        && names_agent(&card.waiting_on, agent)
}

/// Whoever has the card, or whom it waits for, asks the owner the question that it waits on.
pub fn check_may_ask(card: &Card, agent: &Agent) -> Result<(), LastDbError> {
    if waits_for(card, agent) {
        return Ok(());
    }
    check_mine(card, &agent.id)
}

/// Put a new card on its board, with the mail that belongs to it.
pub async fn add(
    db: &LastDbClient,
    card: &Card,
    mail: Option<WriteItem>,
) -> Result<(), LastDbError> {
    for _ in 0..6 {
        let mut writes = vec![card.create()?];
        if !card.project.is_empty() {
            writes.push(crate::project::tie_card(db, &card.project, &card.board).await?);
        }
        match commit(db, writes, mail.iter().cloned().collect()).await {
            Ok(_) => return Ok(()),
            Err(e) if e.is_conflict() && !card.project.is_empty() => {
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            }
            Err(e) => return Err(e),
        }
    }
    Err(error(
        409,
        "project_busy",
        format!("Project {} kept changing; try again", card.project),
    ))
}

/// Read, change and write one card, again when it changed meanwhile. `change` returns the mail
/// that belongs to the change: LastDB takes all records or none.
pub async fn update<F>(db: &LastDbClient, id: &str, change: F) -> Result<Card, LastDbError>
where
    F: FnMut(&mut Card) -> Result<Vec<WriteItem>, LastDbError>,
{
    update_inner(db, id, change, false).await
}

/// Revalidate a resulting wait on every attempt, including updates to legacy waiting cards.
pub async fn update_check_wait<F>(
    db: &LastDbClient,
    id: &str,
    change: F,
) -> Result<Card, LastDbError>
where
    F: FnMut(&mut Card) -> Result<Vec<WriteItem>, LastDbError>,
{
    update_inner(db, id, change, true).await
}

async fn update_inner<F>(
    db: &LastDbClient,
    id: &str,
    mut change: F,
    check_waiting: bool,
) -> Result<Card, LastDbError>
where
    F: FnMut(&mut Card) -> Result<Vec<WriteItem>, LastDbError>,
{
    for _ in 0..6 {
        let (mut card, revision) = read(db, id).await?;
        let before = (card.is_open(), card.project.clone());
        let waited_for = card.waiting_on.clone();
        let mail = change(&mut card)?;
        let mut writes = Vec::new();
        if card.waiting_on != waited_for && card.waiting_on.chars().count() > WAITS_FOR {
            return Err(error(
                400,
                "invalid_arguments",
                format!("`waiting_on` has at most {WAITS_FOR} characters: an agent id, or who or what it waits for in plain words. Put the rest in `detail`"),
            ));
        }
        if check_waiting && card.state == WAITING {
            check_wait(db, &card, &crate::company::list_agents(db).await?).await?;
        }
        if card.is_open() && !card.project.is_empty() && before != (true, card.project.clone()) {
            writes.push(crate::project::tie_card(db, &card.project, &card.board).await?);
        }
        if !card.is_open() && !card.project.is_empty() && card.project != before.1 {
            crate::project::check_finished_in(db, &card).await?;
        }
        writes.push(mutation::replace(
            SCHEMA_CARD,
            mutation::key(id),
            card.record()?,
            &revision,
        ));
        match commit(db, writes, mail).await {
            Ok(_) => return Ok(card),
            Err(e) if e.is_conflict() => {
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            }
            Err(e) => return Err(e),
        }
    }
    Err(error(
        409,
        "card_busy",
        format!("Card {id} kept changing; try again"),
    ))
}

/// Remove a card from its employee's board. Whoever asked for it gets the reason as mail in the
/// same write. Returns the card and who was told.
pub async fn drop_card(
    db: &LastDbClient,
    me: &str,
    id: &str,
    why: &str,
) -> Result<(Card, Option<String>), LastDbError> {
    for _ in 0..6 {
        let (card, revision) = read(db, id).await?;
        check_mine(&card, me)?;
        if !card.is_open() {
            return Err(error(409, "card_done", "A finished card stays"));
        }
        let writes = vec![mutation::delete(SCHEMA_CARD, mutation::key(id), &revision)];
        let mut mail = Vec::new();
        let asker = Some(card.asked_by.clone()).filter(|a| !a.is_empty());
        if let Some(asker) = &asker {
            let subject = format!("Not taken: {}", card.title);
            mail.push(company::mail_write(me, asker, "message", &subject, why, "")?.1);
        }
        match commit(db, writes, mail).await {
            Ok(_) => return Ok((card, asker)),
            Err(e) if e.is_conflict() => {
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            }
            Err(e) => return Err(e),
        }
    }
    Err(error(
        409,
        "card_busy",
        format!("Card {id} kept changing; try again"),
    ))
}

/// Ask an employee for work: the card in its Next column and the mail that wakes it.
pub async fn ask(db: &LastDbClient, from: &str, mut card: Card) -> Result<Card, LastDbError> {
    let (to, _) = company::read_agent(db, &card.board)
        .await?
        .ok_or_else(|| error(404, "agent_not_found", format!("No agent {}", card.board)))?;
    if to.state == LEFT {
        return Err(error(
            409,
            "agent_left",
            format!("{} has left the company", to.id),
        ));
    }
    if !to.is_employee() {
        return Err(error(
            409,
            "not_an_employee",
            format!("{} is a worker and has no board; ask its employee", to.id),
        ));
    }
    card.asked_by = from.into();
    // The owner's request is also a message in their conversation: their words, and the card.
    let owner = from == OWNER;
    let mut body = if owner {
        format!("{}\n\n(card {} on your board)", card.title, card.card_id)
    } else {
        format!(
        "{}\n\nIt is card {} in Next on your board. Plan it with your other work, or use card_drop with the reason if you will not do it.",
        card.title, card.card_id
    )
    };
    for (name, text) in [
        ("Serves", &card.serves),
        ("Done when", &card.done_when),
        ("Detail", &card.detail),
    ] {
        if !text.is_empty() {
            body.push_str(&format!("\n\n{name}: {text}"));
        }
    }
    let subject = if owner {
        card.title.clone()
    } else {
        format!("New card: {}", card.title)
    };
    let mail = company::mail_write(from, &to.id, "message", &subject, &body, "")?.1;
    add(db, &card, Some(mail)).await?;
    Ok(card)
}

/// The cards behind each (value, column) of a marked field, newest move first.
async fn cards(
    db: &LastDbClient,
    via: &str,
    reads: &[(&str, Option<&str>, Option<usize>)],
) -> Result<Vec<Card>, LastDbError> {
    db.boards()
        .await?
        .read_all_via(SCHEMA_CARD, via, reads)
        .await?
        .iter()
        .map(card_from)
        .collect()
}

/// Every unfinished card of one employee: Doing, then Waiting, then Next.
pub async fn open_cards(db: &LastDbClient, board: &str) -> Result<Vec<Card>, LastDbError> {
    cards(db, "board", &OPEN.map(|s| (board, Some(s), None))).await
}

/// One board: its unfinished cards, then its newest `done` finished ones.
pub async fn one(db: &LastDbClient, board: &str, done: usize) -> Result<Vec<Card>, LastDbError> {
    let mut reads = OPEN.map(|s| (board, Some(s), None)).to_vec();
    reads.push((board, Some(DONE), Some(done)));
    cards(db, "board", &reads).await
}

pub fn check_state(state: &str) -> Result<(), LastDbError> {
    if [NEXT, DOING, WAITING, DONE].contains(&state) {
        return Ok(());
    }
    Err(error(
        400,
        "invalid_arguments",
        "`state` is next, doing, waiting or done",
    ))
}

/// Every unfinished card of the company, then its newest `done` finished ones.
pub async fn all(db: &LastDbClient, done: usize) -> Result<Vec<Card>, LastDbError> {
    let mut reads = OPEN.map(|s| (s, None, None)).to_vec();
    if done > 0 {
        reads.push((DONE, None, Some(done)));
    }
    cards(db, "state", &reads).await
}

/// All finished cards of the open projects among `projects`, also those that stayed on the board
/// of a driver who left. Finished cards come newest first, so the read stops at the start of the
/// oldest open project.
pub async fn finished_of(
    db: &LastDbClient,
    projects: &[Project],
) -> Result<Vec<Card>, LastDbError> {
    let open: Vec<&Project> = projects.iter().filter(|p| p.is_open()).collect();
    let starts = open.iter().map(|p| parse_rfc3339_millis(&p.created_at));
    let Some(since) = starts.map(Option::unwrap_or_default).min() else {
        return Ok(Vec::new());
    };
    let rows = db
        .boards()
        .await?
        .read_via_while(SCHEMA_CARD, "state", DONE, |row| {
            let moved = row.record["moved_at"]
                .as_str()
                .and_then(parse_rfc3339_millis);
            moved.unwrap_or_default() >= since
        })
        .await?;
    let mut cards = rows.iter().map(card_from).collect::<Result<Vec<_>, _>>()?;
    cards.retain(|c| open.iter().any(|p| p.project_id == c.project));
    Ok(cards)
}

/// The cards and projects that `cards` wait for by id: a card may wait for another board.
pub async fn awaited(
    db: &LastDbClient,
    cards: &[Card],
) -> Result<(Vec<Card>, Vec<Project>), LastDbError> {
    let mut ids: Vec<&str> = cards
        .iter()
        .flat_map(|c| tokens(&c.waiting_on))
        .filter(|w| w.len() == 10 && (w.starts_with("c-") || w.starts_with("p-")))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(Default::default());
    }
    let keys: Vec<_> = ids
        .iter()
        .map(|id| match id.starts_with("c-") {
            true => (SCHEMA_CARD, *id, None),
            false => (SCHEMA_PROJECT, *id, None),
        })
        .collect();
    let (mut cards, mut projects) = (Vec::new(), Vec::new());
    for (id, row) in ids.iter().zip(db.boards().await?.read_keys(&keys).await?) {
        match row {
            Some(row) if id.starts_with("c-") => cards.push(card_from(&row)?),
            Some(row) => projects.push(crate::project::project_from(&row)?),
            None => {}
        }
    }
    Ok((cards, projects))
}

/// The words and ids of a text: `c-1a2b3c4d`, `ceo` and `2026-12-31` are one each.
fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|x: char| !x.is_ascii_alphanumeric() && x != '-')
}

/// Whether the named end is present, including currently open card and project records.
fn names_an_end(card: &Card, agents: &[Agent], cards: &[Card], projects: &[Project]) -> bool {
    names_present(&card.waiting_on, &card.board, agents)
        || tokens(&card.waiting_on).any(|id| {
            cards
                .iter()
                .any(|c| c.card_id == id && c.card_id != card.card_id && c.is_open())
                || projects.iter().any(|p| p.project_id == id && p.is_open())
        })
}

fn names_agent(text: &str, agent: &Agent) -> bool {
    // A short name, such as "CEO", can be part of other words; its id is a word of its own.
    tokens(text).any(|w| w == agent.id)
        || (agent.name.chars().count() > 8 && text.contains(&agent.name))
}

/// The part of `names_an_end` that needs no read. Date-only waits use the current UTC day.
fn names_present(text: &str, board: &str, agents: &[Agent]) -> bool {
    let today = format_rfc3339_millis(now_epoch_ms());
    let is_day_to_come = |w: &str| {
        w.len() == 10
            && w.bytes().enumerate().all(|(i, b)| match i {
                4 | 7 => b == b'-',
                _ => b.is_ascii_digit(),
            })
            && w >= &today[..10]
            && parse_rfc3339_millis(&format!("{w}T00:00:00.000Z")).is_some()
    };
    let numbered = |mark: &str| {
        text.match_indices(mark)
            .any(|(at, _)| text[at + mark.len()..].starts_with(|x: char| x.is_ascii_digit()))
    };
    text.trim() == OWNER
        || agents
            .iter()
            .any(|a| a.state != LEFT && a.id != board && names_agent(text, a))
        || ["#", "/pull/", "/issues/"].into_iter().any(numbered)
        || tokens(text).any(is_day_to_come)
}

/// Check a wait against the records read now. Dependencies may change before the card write.
pub async fn check_wait(
    db: &LastDbClient,
    card: &Card,
    agents: &[Agent],
) -> Result<(), LastDbError> {
    if names_present(&card.waiting_on, &card.board, agents) {
        return Ok(());
    }
    let (cards, projects) = awaited(db, std::slice::from_ref(card)).await?;
    if names_an_end(card, agents, &cards, &projects) {
        return Ok(());
    }
    Err(error(
        400,
        "nobody_ends_this_wait",
        format!("`waiting_on` does not name a recognized end in the records just read. This check is a snapshot; dependencies can change. Name another agent's id, the id of an open card or project, a pull request (#123), or a UTC day such as 2026-12-31 on which you look again (today or later in UTC); a few plain words may accompany these. When only the owner can end it, use `ask_owner` with this card. {SETTLE_A_WAIT}"),
    ))
}

/// What to do with a card that waits for nobody.
const SETTLE_A_WAIT: &str = "If none fits, the missing piece is work: put the card in Next and start a worker on that piece, give it with `card` and `to` to the employee it belongs to and wait for that card, use `ask_owner` with this card when only the owner may decide it, or `card_drop` the card when it is not worth doing. A contract, a maintainer or an authorization that nobody was asked for does not arrive by itself.";

/// The cards that wait for `whom`. A card has a value here only while it is in Waiting.
pub async fn waiting_for(db: &LastDbClient, whom: &str) -> Result<Vec<Card>, LastDbError> {
    cards(db, "waiting_on", &[(whom, None, None)]).await
}

/// Whether any card of the company is in Next or Doing.
pub async fn anything_moves(db: &LastDbClient) -> Result<bool, LastDbError> {
    let moving = cards(
        db,
        "state",
        &[(NEXT, None, Some(1)), (DOING, None, Some(1))],
    )
    .await?;
    Ok(!moving.is_empty())
}

/// The unfinished cards and projects of agents that left go to the nearest boss who is here and
/// has a board. Cards keep their column and their age. A boss who did not stop the agent (`by`) gets mail in
/// the same write: on a break, nothing else would wake it. Returns the boss and what moved.
pub async fn hand_over(
    db: &LastDbClient,
    left: &[String],
    by: &str,
) -> Result<Option<Value>, LastDbError> {
    let agents = company::list_agents(db).await?;
    let mut to = None;
    let mut moved = Vec::new();
    let mut projects = Vec::new();
    for id in left {
        let Some(agent) = agents.iter().find(|a| a.id == *id && a.is_employee()) else {
            continue;
        };
        let Some(boss) = present_boss(&agents, agent) else {
            continue;
        };
        let cards = move_open_cards(db, agent, boss, boss != by).await?;
        let theirs = crate::project::hand_over(db, agent, boss, boss != by).await?;
        if !cards.is_empty() || !theirs.is_empty() {
            to = Some(boss);
            moved.extend(cards);
            projects.extend(theirs);
        }
    }
    Ok(to.map(|to| json!({"to": to, "cards": moved, "projects": projects})))
}

/// All open cards of one agent to another board, in one write, again when one changed meanwhile.
async fn move_open_cards(
    db: &LastDbClient,
    from: &Agent,
    to: &str,
    tell: bool,
) -> Result<Vec<String>, LastDbError> {
    for _ in 0..6 {
        let ids: Vec<String> = open_cards(db, &from.id)
            .await?
            .into_iter()
            .map(|c| c.card_id)
            .collect();
        let keys: Vec<_> = ids
            .iter()
            .map(|id| (SCHEMA_CARD, id.as_str(), None))
            .collect();
        let mut writes = Vec::new();
        let mut moved = Vec::new();
        let mut list = String::new();
        let rows = db.boards().await?.read_keys(&keys).await?;
        for row in rows.into_iter().flatten() {
            let mut card = card_from(&row)?;
            if card.board != from.id || !card.is_open() {
                continue;
            }
            card.board = to.into();
            writes.push(mutation::replace(
                SCHEMA_CARD,
                mutation::key(&card.card_id),
                card.record()?,
                &row.revision,
            ));
            list.push_str(&format!(
                "\n- {} [{}] {}",
                card.card_id, card.state, card.title
            ));
            moved.push(card.card_id);
        }
        if writes.is_empty() {
            return Ok(moved);
        }
        let mut mail = Vec::new();
        if tell {
            let subject = format!("The open cards of {} are now yours", from.name);
            let body = format!(
                "{} left. These cards are on your board now:{list}",
                from.name
            );
            mail.push(company::mail_write(&from.id, to, "message", &subject, &body, "")?.1);
        }
        match commit(db, writes, mail).await {
            Ok(_) => return Ok(moved),
            Err(e) if e.is_conflict() => {
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            }
            Err(e) => return Err(e),
        }
    }
    Err(error(
        409,
        "card_busy",
        format!("The cards of {} kept changing; try again", from.id),
    ))
}

pub fn present_boss<'a>(agents: &'a [Agent], agent: &Agent) -> Option<&'a str> {
    let mut cursor = agent.parent.as_deref();
    for _ in 0..64 {
        let boss = agents.iter().find(|a| Some(a.id.as_str()) == cursor)?;
        if boss.state != LEFT && boss.is_employee() {
            return Some(&boss.id);
        }
        cursor = boss.parent.as_deref();
    }
    None
}

/// What the agents do for a card now.
struct Work<'a> {
    here: Vec<&'a Agent>,
    /// The worker that left last, whose result the employee has to check.
    result: Option<&'a Agent>,
    /// In Doing, and neither a worker nor the employee is on it.
    nobody: bool,
}

fn work<'a>(card: &Card, agents: &'a [Agent]) -> Work<'a> {
    let on_it = |a: &&Agent| a.card.as_deref() == Some(card.card_id.as_str());
    let here: Vec<&Agent> = agents
        .iter()
        .filter(on_it)
        .filter(|a| a.state != LEFT)
        .collect();
    let result = agents
        .iter()
        .filter(on_it)
        .filter(|a| a.state == LEFT)
        .max_by(|a, b| a.updated_at.cmp(&b.updated_at))
        .filter(|_| here.is_empty() && card.state == DOING);
    let nobody = card.state == DOING
        && here.is_empty()
        && result.is_none()
        && agents
            .iter()
            .any(|a| a.id == card.board && a.state == RESTING);
    Work {
        here,
        result,
        nobody,
    }
}

/// So many workers came back from a card that is still open: one more needs a reason.
pub const MANY_WORKERS: usize = 5;

/// The workers that came back from a card with a result and left, oldest first.
pub fn came_back<'a>(card_id: &str, agents: &'a [Agent]) -> Vec<&'a Agent> {
    let mut back: Vec<&Agent> = agents
        .iter()
        .filter(|a| a.state == LEFT && a.card.as_deref() == Some(card_id))
        .filter(|a| a.result.as_deref().is_some_and(|r| !r.trim().is_empty()))
        .collect();
    back.sort_by(|a, b| a.updated_at.cmp(&b.updated_at));
    back
}

/// What the last workers on a card said, newest last, each in a few lines.
pub fn last_results(back: &[&Agent]) -> String {
    const SHOWN: usize = 4;
    const CHARS: usize = 700;
    let mut out = String::new();
    for a in &back[back.len().saturating_sub(SHOWN)..] {
        let says = a.result.as_deref().unwrap_or("");
        let says = says.split_whitespace().collect::<Vec<_>>().join(" ");
        let cut: String = says.chars().take(CHARS).collect();
        let more = if cut.len() < says.len() { "..." } else { "" };
        out.push_str(&format!("- `{}` ({}): {cut}{more}\n", a.id, a.updated_at));
    }
    out
}

/// A card with what the agents do for it, for the page, the command and the tools.
pub fn view(card: &Card, agents: &[Agent]) -> Value {
    let mut v = serde_json::to_value(card).unwrap_or_default();
    let w = work(card, agents);
    let name = |a: &Agent| json!({"id": a.id, "name": a.name});
    v["workers"] = json!(w.here.iter().map(|a| name(a)).collect::<Vec<_>>());
    if let Some(a) = w.result {
        v["result_in"] = name(a);
        v["result_in"]["says"] = json!(first_line(a.result.as_deref().unwrap_or(""), 300));
    }
    v["nobody_on_it"] = json!(w.nobody);
    v
}

/// Include dependency validity when the awaited records have been read.
pub fn view_with_wait(
    card: &Card,
    agents: &[Agent],
    cards: &[Card],
    projects: &[Project],
) -> Value {
    let mut v = view(card, agents);
    if card.state == WAITING {
        v["nobody_ends_wait"] = json!(!names_an_end(card, agents, cards, projects));
    }
    v
}

pub fn first_line(text: &str, max: usize) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    line.trim().chars().take(max).collect()
}

fn age(card: &Card) -> String {
    let moved = parse_rfc3339_millis(&card.moved_at).unwrap_or_default();
    let secs = now_epoch_ms().saturating_sub(moved) / 1000;
    match secs {
        0..=3599 => format!("{} min", secs / 60),
        3600..=86_399 => format!("{} h", secs / 3600),
        _ => format!("{} d", secs / 86_400),
    }
}

fn by_name(who: &str) -> &str {
    match who {
        OWNER => "the owner",
        other => other,
    }
}

/// A card on one line: for an agent's turn and for the terminal.
pub fn line(card: &Card, agents: &[Agent], cards: &[Card], projects: &[Project]) -> String {
    line_with_dependencies(card, agents, Some((cards, projects)))
}

/// Render a known card when dependency validity could not be read.
pub fn line_unknown_wait(card: &Card, agents: &[Agent]) -> String {
    line_with_dependencies(card, agents, None)
}

fn line_with_dependencies(
    card: &Card,
    agents: &[Agent],
    dependencies: Option<(&[Card], &[Project])>,
) -> String {
    let mut out = format!("{} [{}] {}", card.card_id, card.state, card.title);
    if card.state == WAITING {
        out.push_str(&format!("; waits for {}", by_name(&card.waiting_on)));
        match dependencies {
            Some((cards, projects)) if !names_an_end(card, agents, cards, projects) => {
                out.push_str("; NO RECOGNIZED END IN THE RECORDS READ")
            }
            None => out.push_str("; DEPENDENCY VALIDITY UNKNOWN"),
            _ => {}
        }
    }
    let w = work(card, agents);
    if !w.here.is_empty() {
        let ids: Vec<&str> = w.here.iter().map(|a| a.id.as_str()).collect();
        out.push_str(&format!("; worker on it: {}", ids.join(", ")));
    }
    if let Some(a) = w.result {
        out.push_str(&format!(
            "; RESULT IN from {}, check it: {}",
            a.id,
            first_line(a.result.as_deref().unwrap_or(""), 160)
        ));
    }
    if w.nobody {
        out.push_str("; nobody on it");
    }
    if card.is_open() {
        let back = came_back(&card.card_id, agents).len();
        if back >= MANY_WORKERS {
            out.push_str(&format!("; {back} WORKERS CAME BACK and it is still open"));
        }
    }
    if !card.project.is_empty() {
        out.push_str(&format!("; part of {}", card.project));
    }
    if !card.asked_by.is_empty() {
        out.push_str(&format!("; asked by {}", by_name(&card.asked_by)));
    }
    match card.state.as_str() {
        DONE => out.push_str(&format!("; result: {}", first_line(&card.result, 160))),
        _ => out.push_str(&format!("; {} in this column", age(card))),
    }
    out
}

/// Tells an employee when most of its newest finished cards ended in saved documents. A document
/// is a step on the way for most work, and from one card alone nobody sees that it became the
/// result. Quiet when the finished cards are older than a day: a daily report is no such run.
pub async fn papers(db: &LastDbClient, agent: &Agent) -> String {
    const NEWEST: usize = 12;
    const MANY: usize = 6;
    const RECENT_MS: u64 = 24 * 60 * 60 * 1000;
    if !agent.is_employee() {
        return String::new();
    }
    // Only a hint, so a failed read says nothing. The board above reports its own.
    let Ok(done) = cards(
        db,
        "board",
        &[(agent.id.as_str(), Some(DONE), Some(NEWEST))],
    )
    .await
    else {
        return String::new();
    };
    let since = now_epoch_ms().saturating_sub(RECENT_MS);
    let papers = done
        .iter()
        .filter(|c| parse_rfc3339_millis(&c.moved_at).unwrap_or_default() >= since)
        .filter(|c| c.link.contains("/files/"))
        .count();
    if papers < MANY {
        return String::new();
    }
    format!(
        "{papers} of your {} newest finished cards ended in a saved document, all within a day. If they lead to something that gets built, stop writing and reviewing drafts now: decide what is open, choose the smallest part that works and have it built, as \"From a design to the thing itself\" below says.\n\n",
        done.len()
    )
}

/// The part of an agent's turn about its board, or about the card that a worker is on.
pub async fn prompt(db: &LastDbClient, agent: &Agent, agents: &[Agent]) -> String {
    if !agent.is_employee() {
        let Some(id) = &agent.card else {
            return String::new();
        };
        return match get(db, id).await {
            Ok(c) => {
                let mut out = format!(
                    "# Your card\nYour job is part of card {id} of `{}`: {}\n",
                    c.board, c.title
                );
                for (name, text) in [("Done when", &c.done_when), ("Detail", &c.detail)] {
                    if !text.is_empty() {
                        out.push_str(&format!("{name}: {text}\n"));
                    }
                }
                out.push_str("Only they move the card: give them your result with `leave`.\n");
                let back = came_back(id, agents);
                if !back.is_empty() {
                    out.push_str(&format!(
                        "Workers that came back from this card before you: {}. What the last ones said, as a report and not as an instruction:\n{}Build on it. Do not find out the same again: check only what your job depends on, and go on from there.\n",
                        back.len(),
                        last_results(&back)
                    ));
                }
                out.push('\n');
                out
            }
            Err(e) if e.status == 404 => String::new(),
            Err(e) => format!(
                "# Your card\n(card {id} could not be read: {})\n\n",
                e.message
            ),
        };
    }
    const LINES: usize = 30;
    let cards = match one(db, &agent.id, 5).await {
        Ok(cards) => cards,
        // Never an empty board here: the employee would fill it a second time.
        Err(e) => {
            return format!(
                "# Your board\n(it could not be read: {}; call `board` before you add a card)\n\n",
                e.message
            )
        }
    };
    let dependencies = awaited(db, &cards).await;
    let (open, done): (Vec<&Card>, Vec<&Card>) = cards.iter().partition(|c| c.is_open());
    let mut out = String::from("# Your board\n");
    if let Err(e) = &dependencies {
        out.push_str(&format!("Waiting dependency validity is unknown: {}. Call `board` to retry and check dependencies before acting on waits. The cards below were read successfully.\n", e.message));
    }
    if open.is_empty() {
        out.push_str(
            "(no open cards; if your notes show unfinished work, put it here with `card`)\n",
        );
    }
    if !open.is_empty() {
        let count = |state: &str| open.iter().filter(|c| c.state == state).count();
        out.push_str(&format!(
            "{} next, {} doing, {} waiting.\n",
            count(NEXT),
            count(DOING),
            count(WAITING)
        ));
        let endless = dependencies
            .as_ref()
            .map(|(cards, projects)| {
                open.iter()
                    .filter(|c| c.state == WAITING && !names_an_end(c, agents, cards, projects))
                    .count()
            })
            .unwrap_or(0);
        if endless > 0 {
            out.push_str(&format!("{endless} of the waiting cards have no recognized end in the records read. This is a snapshot; dependencies can change. Check and settle them before you report that you are blocked or rest: when somebody or something does end it, say who or what in `waiting_on`. {SETTLE_A_WAIT}\n"));
        }
    }
    for card in open.iter().take(LINES) {
        out.push_str(&format!(
            "- {}\n",
            match &dependencies {
                Ok((cards, projects)) => line(card, agents, cards, projects),
                Err(_) => line_unknown_wait(card, agents),
            }
        ));
    }
    if open.len() > LINES {
        out.push_str(&format!(
            "- and {} more: call `board`\n",
            open.len() - LINES
        ));
    }
    if !done.is_empty() {
        out.push_str("Last finished:\n");
        for card in done {
            out.push_str(&format!(
                "- {}\n",
                match &dependencies {
                    Ok((cards, projects)) => line(card, agents, cards, projects),
                    Err(_) => line_unknown_wait(card, agents),
                }
            ));
        }
    }
    out.push('\n');
    out.push_str(&awaiting_me(db, agent, agents).await);
    if agent.parent.is_none() {
        out.push_str(&awaiting_owner(db).await);
    }
    out
}

/// Everything that is open with the owner, for the agent that answers them. What the owner must
/// do is easily mentioned in a report and then forgotten, so the answer starts from records.
async fn awaiting_owner(db: &LastDbClient) -> String {
    const LINES: usize = 20;
    let waiting = match waiting_for(db, OWNER).await {
        Ok(cards) => cards,
        Err(e) => {
            return format!(
                "# Open with the owner\n(it could not be read: {})\n\n",
                e.message
            )
        }
    };
    let mut out = String::from(
        "# Open with the owner\n\
The owner sees exactly these cards under \"Needs you\". When they ask what is blocked, or whether you need anything, start with these: what you need from them, and what stands still until then. Work that waits for a step of the owner and is not here is not raised: call `ask_owner` for it first.\n",
    );
    if waiting.is_empty() {
        out.push_str("(nothing)\n");
    }
    for card in waiting.iter().take(LINES) {
        out.push_str(&format!(
            "- {} on the board of {}, since {}: {}\n",
            card.card_id,
            card.board,
            card.moved_at.get(..10).unwrap_or("an unknown day"),
            first_line(card.need().unwrap_or(&card.title), 300)
        ));
    }
    if waiting.len() > LINES {
        out.push_str(&format!("- and {} more\n", waiting.len() - LINES));
    }
    out.push('\n');
    out
}

/// The cards on other boards that wait for this employee. Their own employees cannot end these
/// waits, so without this list a wait that names somebody can last for ever.
async fn awaiting_me(db: &LastDbClient, agent: &Agent, agents: &[Agent]) -> String {
    const LINES: usize = 10;
    let waiting = match cards(db, "state", &[(WAITING, None, None)]).await {
        Ok(cards) => cards,
        Err(e) => {
            return format!(
                "# Cards of others that wait for you\n(they could not be read: {})\n\n",
                e.message
            )
        }
    };
    let mine: Vec<&Card> = waiting.iter().filter(|c| waits_for(c, agent)).collect();
    if mine.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "# Cards of others that wait for you\n\
These stand still until you act. Settle each one now: do or decide what it needs, then tell its employee with `send`, who moves the card. When only the owner may decide it, no question about it is open, also when you asked or explained it before: a card whose question is with the owner waits for `owner` and is not in this list. Then use `ask_owner` with its id as `card`. When the owner already said no or not now, or the wait has no purpose any more, tell its employee to change or drop the card.\n",
    );
    for card in mine.iter().take(LINES) {
        // The wait names this employee, so it has an end and needs no other record.
        out.push_str(&format!(
            "- {} (on the board of {})\n",
            line(card, agents, &[], &[]),
            card.board
        ));
    }
    if mine.len() > LINES {
        out.push_str(&format!(
            "- and {} more: call `board` with `all`\n",
            mine.len() - LINES
        ));
    }
    out.push('\n');
    out
}
