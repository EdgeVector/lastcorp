//! Where the cards and projects are, and how a change to them reaches LastDB.
//!
//! There is one set of `lastcorp/Card` and `lastcorp/Project` records. When the owner's chat has
//! a database of its own, that set is in the chat database, so that a phone reads the same
//! records as this computer. The company's database names the place in one document. Every
//! process finds the boards through it (`LastDbClient::boards`), also a command in a terminal
//! that does not know the chat database. Without that document they are with the company's
//! other records.
//!
//! The move to the chat database loses no change of any other process, of this version or an
//! earlier one. Its last step is one write that names the new place and takes away every old
//! record at the revision that was copied. When a record changed meanwhile, the whole write is
//! refused and the copy starts again. After it an older writer finds no record to change, and a
//! card that it still adds in the old place is brought over by `adopt`.
//!
//! Only one process moves at a time. It holds a lease: one document in each of the two databases,
//! under `MOVE_DOC`. The last write replaces the lease in the company's database, and every write
//! of the copy replaces the one in the chat database, each at the revision that this process
//! wrote. Whoever takes the lease makes those writes of the process before it fail for good.
//!
//! One LastDB write goes to one database, and a change of a card often belongs together with
//! mail, which stays in the company's database. So the mail is first written beside the card,
//! in the same write, and then moved to its inbox. The key stays the same, so a second try
//! never makes a second message. `sweep` moves what a stop left behind.
use crate::company::{self, error};
use crate::lastdb::{mutation, LastDbClient, LastDbError, StoredRecord, BOARDS_DOC};
use crate::schemas::{
    SCHEMA_AGENT_DOC, SCHEMA_CARD, SCHEMA_CHAT_BOARD, SCHEMA_COMM_MESSAGE, SCHEMA_PROJECT,
};
use lastdb_app_client::WriteItem;
use serde_json::{json, Value};
use std::collections::HashMap;

/// Records in one write of the move.
const BATCH: usize = 20;
/// Runs of the move while other processes change records.
const TRIES: usize = 5;
/// The lease of the move, in both databases.
const MOVE_DOC: &str = "boards-move";
/// Records that `adopt` is bringing over.
const STRAY_PREFIX: &str = "boards-stray-";

/// Write a change of cards and projects with the mail that belongs to it: all of it or none.
pub async fn commit(
    db: &LastDbClient,
    writes: Vec<WriteItem>,
    mail: Vec<WriteItem>,
) -> Result<(), LastDbError> {
    let boards = db.boards().await?;
    let first = writes.len();
    let mut all = writes;
    all.extend(mail.iter().cloned());
    let revisions = boards.write_list(all).await?;
    if !boards.is_separate_from(db) {
        return Ok(());
    }
    // The change is made. Mail that does not get through now is moved by `sweep`.
    for (item, revision) in mail.into_iter().zip(revisions.into_iter().skip(first)) {
        if let Err(e) = move_mail(db, &boards, item, &revision).await {
            eprintln!(
                "lastcorp: board mail waits for its inbox: {}: {}",
                e.code, e.message
            );
        }
    }
    Ok(())
}

/// Put one message in its inbox and take it out of the boards' database.
async fn move_mail(
    db: &LastDbClient,
    boards: &LastDbClient,
    item: WriteItem,
    revision: &str,
) -> Result<(), LastDbError> {
    let WriteItem::Create(message) = &item else {
        return Err(error(
            500,
            "board_mail",
            "Board mail is always a new message",
        ));
    };
    let key = message.key.clone();
    let id = message.record.0.get("msg_id").cloned();
    match db.write_list(vec![item]).await {
        Ok(_) => {}
        // Another process moved it, or an earlier try did and its answer was lost.
        Err(e) if e.is_conflict() => {
            let there = db
                .read_one(SCHEMA_COMM_MESSAGE, &key.hash, key.range.as_deref())
                .await?;
            if there.is_none_or(|row| Some(&row.record["msg_id"]) != id.as_ref()) {
                return Err(e);
            }
        }
        Err(e) => return Err(e),
    }
    let taken = mutation::delete(SCHEMA_COMM_MESSAGE, key, revision);
    match boards.write_list(vec![taken]).await {
        Err(e) if !e.is_conflict() => Err(e),
        _ => Ok(()),
    }
}

/// Move the messages that a stop left beside the boards to their inboxes.
pub async fn sweep(db: &LastDbClient) -> Result<(), LastDbError> {
    let boards = db.boards().await?;
    if !boards.is_separate_from(db) {
        return Ok(());
    }
    for row in boards.read_all_in_schema(SCHEMA_COMM_MESSAGE).await? {
        let range = row.key.range.as_deref().unwrap_or_default();
        let message = mutation::create(
            SCHEMA_COMM_MESSAGE,
            mutation::key_range(&row.key.hash, range),
            mutation::object(row.record)?,
        );
        move_mail(db, &boards, message, &row.revision).await?;
    }
    Ok(())
}

/// Bring the boards into the chat database, once, when that is a database of its own. The
/// server calls this before any agent works. A failure before the last write of `move_boards`
/// leaves the company as it was, and the next start tries again.
pub async fn settle(db: &LastDbClient) -> Result<(), LastDbError> {
    let chat = db.chat();
    if !chat.is_separate_from(db) {
        return Ok(());
    }
    chat.place_schemas().await?;
    for _ in 0..TRIES {
        if db.boards().await?.is_separate_from(db) {
            break;
        }
        match move_boards(db, &chat).await {
            // Somebody changed a record, or another server made the move: look again.
            Err(e) if e.is_conflict() => {}
            done => done?,
        }
    }
    if !db.boards().await?.is_separate_from(db) {
        return Err(error(
            409,
            "boards_busy",
            "The cards and projects kept changing",
        ));
    }
    adopt(db).await?;
    // For a phone, which sees only this database: the boards here are complete.
    if chat
        .read_one(SCHEMA_AGENT_DOC, company::COMPANY, Some(BOARDS_DOC))
        .await?
        .is_none()
    {
        match chat.write_list(vec![place_doc(&chat)?]).await {
            Err(e) if !e.is_conflict() => return Err(e),
            _ => {}
        }
    }
    // Copies of whole boards that an earlier version made for the phone.
    let old = chat.read_all_in_schema(SCHEMA_CHAT_BOARD).await?;
    for rows in old.chunks(BATCH) {
        chat.delete_records(SCHEMA_CHAT_BOARD, rows).await?;
    }
    sweep(db).await
}

/// The document that says where the cards and projects are.
fn place_doc(chat: &LastDbClient) -> Result<WriteItem, LastDbError> {
    let doc = company::doc_record(
        company::COMPANY,
        BOARDS_DOC,
        "setting",
        "The database of the cards and projects",
        &chat.database_selector().unwrap_or_default(),
        "lastcorp",
    );
    Ok(mutation::create(
        SCHEMA_AGENT_DOC,
        mutation::key_range(company::COMPANY, BOARDS_DOC),
        mutation::object(doc)?,
    ))
}

/// Copy the boards to `chat`, check the copy, then name the new place and take the old records
/// away in one write. A conflict means that nothing moved.
async fn move_boards(db: &LastDbClient, chat: &LastDbClient) -> Result<(), LastDbError> {
    // Both leases, then proof that the first is still held and nobody finished the move. Who
    // finishes it holds the first lease from before it took the second until its last write. So
    // a process that was overtaken fails this proof, or a write of its copy, and never touches
    // boards that are in use.
    let moving = take_lease(db).await?;
    let mut copying = take_lease(chat).await?;
    let held = db
        .read_one(SCHEMA_AGENT_DOC, company::COMPANY, Some(MOVE_DOC))
        .await?;
    if held.is_none_or(|row| row.revision != moving) {
        return Err(overtaken());
    }
    if db.boards().await?.is_separate_from(db) {
        return Ok(());
    }
    let mut last = vec![place_doc(chat)?, lease_write(Some(&moving))?];
    for schema in [SCHEMA_PROJECT, SCHEMA_CARD] {
        let there = by_id(chat.read_all_in_schema(schema).await?);
        let source = db.read_all_in_schema(schema).await?;
        copy(&source, there, chat, schema, &mut copying).await?;
        last.extend(
            source
                .iter()
                .map(|row| mutation::delete(schema, mutation::key(&row.key.hash), &row.revision)),
        );
    }
    // More records than one write takes: it is refused, and the boards stay in the old place.
    db.write_list(last).await?;
    eprintln!("lastcorp: the cards and projects are in the chat database now");
    Ok(())
}

/// A conflict, as when a write finds another revision: `settle` looks again.
fn overtaken() -> LastDbError {
    LastDbError {
        reason: Some("revision".into()),
        ..error(409, "conflict", "Another process moves the boards")
    }
}

/// Take the lease of a move in the database of `db`. Returns the revision that holds it.
async fn take_lease(db: &LastDbClient) -> Result<String, LastDbError> {
    let held = db
        .read_one(SCHEMA_AGENT_DOC, company::COMPANY, Some(MOVE_DOC))
        .await?;
    let write = lease_write(held.as_ref().map(|row| row.revision.as_str()))?;
    Ok(first(db.write_list(vec![write]).await?))
}

/// The write that takes or keeps a lease, at the revision that holds it now. Each has another
/// text, so each has another revision.
fn lease_write(held: Option<&str>) -> Result<WriteItem, LastDbError> {
    let doc = company::doc_record(
        company::COMPANY,
        MOVE_DOC,
        "setting",
        "The process that moves the cards and projects",
        &uuid::Uuid::new_v4().to_string(),
        "lastcorp",
    );
    let key = mutation::key_range(company::COMPANY, MOVE_DOC);
    let fields = mutation::object(doc)?;
    Ok(match held {
        Some(revision) => mutation::replace(SCHEMA_AGENT_DOC, key, fields, revision),
        None => mutation::create(SCHEMA_AGENT_DOC, key, fields),
    })
}

fn first(revisions: Vec<String>) -> String {
    revisions.into_iter().next().unwrap_or_default()
}

/// Copy records without replacing or removing anything already at the destination, and check it.
async fn copy(
    source: &[StoredRecord],
    mut there: HashMap<String, (Value, String)>,
    to: &LastDbClient,
    schema: &str,
    lease: &mut String,
) -> Result<(), LastDbError> {
    let mut writes = Vec::new();
    for row in source {
        let key = mutation::key(&row.key.hash);
        let fields = mutation::object(row.record.clone())?;
        match there.remove(&row.key.hash) {
            None => writes.push(mutation::create(schema, key, fields)),
            Some((record, _)) if record != row.record => {
                return Err(error(
                    409,
                    "board_copy_conflict",
                    format!("{schema} {} differs at the destination", row.key.hash),
                ));
            }
            Some(_) => {}
        }
    }
    // A destination-only record may have been acknowledged; its origin is not known.
    if !there.is_empty() {
        return Err(error(
            409,
            "board_copy_conflict",
            format!("{schema} has destination-only records"),
        ));
    }
    for batch in writes.chunks(BATCH) {
        let mut all = vec![lease_write(Some(lease.as_str()))?];
        all.extend_from_slice(batch);
        *lease = first(to.write_list(all).await?);
    }
    let copied = by_id(to.read_all_in_schema(schema).await?);
    let same = copied.len() == source.len()
        && source.iter().all(|row| {
            copied
                .get(&row.key.hash)
                .is_some_and(|(record, _)| *record == row.record)
        });
    if same {
        return Ok(());
    }
    Err(error(
        500,
        "board_copy",
        format!("The copy of {schema} differs from its source"),
    ))
}

/// After the move, bring over what an older command or a write that was already on its way still
/// added in the old place. Nothing else puts a card or project there.
///
/// First the record becomes a document of the company, in one write at the revision that was
/// read, so nobody changes it any more. Then it is created in the new place together with a
/// document of the same name, so a second try after a stop sees that it was brought over, also
/// when somebody has dropped the card since.
pub async fn adopt(db: &LastDbClient) -> Result<(), LastDbError> {
    let boards = db.boards().await?;
    if !boards.is_separate_from(db) {
        return Ok(());
    }
    for schema in [SCHEMA_PROJECT, SCHEMA_CARD] {
        for row in db.read_all_in_schema(schema).await? {
            let id = &row.key.hash;
            let slug = format!("{STRAY_PREFIX}{}", uuid::Uuid::new_v4().simple());
            let body = json!({"schema": schema, "id": id, "record": row.record}).to_string();
            db.write_list(vec![
                mutation::delete(schema, mutation::key(id), &row.revision),
                stray_doc(&slug, &body)?,
            ])
            .await?;
        }
    }
    let mut strays = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = db
            .read_range_page(
                SCHEMA_AGENT_DOC,
                company::COMPANY,
                Some(STRAY_PREFIX),
                None,
                cursor.as_deref(),
                100,
            )
            .await?;
        strays.extend(page.records);
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    let mut conflict = None;
    for row in strays {
        let slug = row.key.range.clone().unwrap_or_default();
        let body = row.record["body_markdown"].as_str().unwrap_or_default();
        let stray: Value = serde_json::from_str(body)
            .map_err(|_| error(500, "board_stray", format!("{slug} is not a board record")))?;
        let (schema, id) = (
            stray["schema"].as_str().unwrap_or_default(),
            stray["id"].as_str().unwrap_or_default(),
        );
        let fields = mutation::object(stray["record"].clone())?;
        let writes = vec![
            mutation::create(schema, mutation::key(id), fields),
            stray_doc(&slug, id)?,
        ];
        match boards.write_list(writes).await {
            Ok(_) => eprintln!("lastcorp: brought {id} over from the old place"),
            Err(e) if e.is_conflict() => {
                let done = boards
                    .read_one(SCHEMA_AGENT_DOC, company::COMPANY, Some(&slug))
                    .await?;
                if done.is_none() {
                    conflict.get_or_insert_with(|| {
                        error(
                            409,
                            "board_adoption_conflict",
                            format!("{id} exists twice; the old record remains in {slug}"),
                        )
                    });
                    continue;
                }
            }
            Err(e) => return Err(e),
        }
        if let Err(e) = db.delete_records(SCHEMA_AGENT_DOC, &[row]).await {
            if e.is_conflict() {
                conflict.get_or_insert(e);
            } else {
                return Err(e);
            }
        }
    }
    match conflict {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn stray_doc(slug: &str, body: &str) -> Result<WriteItem, LastDbError> {
    let title = "A card or project from the old place";
    let doc = company::doc_record(company::COMPANY, slug, "setting", title, body, "lastcorp");
    Ok(mutation::create(
        SCHEMA_AGENT_DOC,
        mutation::key_range(company::COMPANY, slug),
        mutation::object(doc)?,
    ))
}

fn by_id(rows: Vec<StoredRecord>) -> HashMap<String, (Value, String)> {
    rows.into_iter()
        .map(|row| (row.key.hash, (row.record, row.revision)))
        .collect()
}
