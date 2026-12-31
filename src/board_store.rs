//! Where the cards and projects are, and how a change to them reaches LastDB.
//!
//! There is one set of `lastcorp/Card` and `lastcorp/Project` records. When the owner's chat has
//! a database of its own, that set is in the chat database, so that a phone reads the same
//! records as this computer. The company's database names the place in one document. Every
//! process finds the boards through it (`LastDbClient::boards`), also a command in a terminal
//! that does not know the chat database. Without that document they are with the company's
//! other records.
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
use serde_json::Value;
use std::collections::HashMap;

/// Records in one write of the move.
const BATCH: usize = 20;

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
    match db.write_list(vec![item]).await {
        Ok(_) => {}
        // It is there: another process moved it.
        Err(e) if e.is_conflict() => {}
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
/// server calls this before any agent works. Until the last step every process reads and
/// writes the old place, so a failure leaves the company as it was and the next start tries
/// again. The old records stay where they are and nothing reads them any more.
pub async fn settle(db: &LastDbClient) -> Result<(), LastDbError> {
    let chat = db.chat();
    if !chat.is_separate_from(db) {
        return Ok(());
    }
    chat.place_schemas().await?;
    if !db.boards().await?.is_separate_from(db) {
        for schema in [SCHEMA_PROJECT, SCHEMA_CARD] {
            copy(db, &chat, schema).await?;
        }
        let place = chat.database_selector().unwrap_or_default();
        let doc = company::doc_record(
            company::COMPANY,
            BOARDS_DOC,
            "setting",
            "The database of the cards and projects",
            &place,
            "lastcorp",
        );
        db.create_record(SCHEMA_AGENT_DOC, company::COMPANY, Some(BOARDS_DOC), doc)
            .await?;
        eprintln!("lastcorp: the boards are in {place} now");
    }
    // Copies of whole boards that an earlier version made for the phone.
    let old = chat.read_all_in_schema(SCHEMA_CHAT_BOARD).await?;
    for rows in old.chunks(BATCH) {
        chat.delete_records(SCHEMA_CHAT_BOARD, rows).await?;
    }
    sweep(db).await
}

/// Make `to` hold exactly the records of `schema` that `from` holds, and check it.
async fn copy(from: &LastDbClient, to: &LastDbClient, schema: &str) -> Result<(), LastDbError> {
    let source = from.read_all_in_schema(schema).await?;
    let mut there = by_id(to.read_all_in_schema(schema).await?);
    let mut writes = Vec::new();
    for row in &source {
        let key = mutation::key(&row.key.hash);
        let fields = mutation::object(row.record.clone())?;
        match there.remove(&row.key.hash) {
            None => writes.push(mutation::create(schema, key, fields)),
            Some((record, revision)) if record != row.record => {
                writes.push(mutation::replace(schema, key, fields, &revision))
            }
            Some(_) => {}
        }
    }
    // Left from an earlier try: gone from the source meanwhile.
    for (id, (_, revision)) in &there {
        writes.push(mutation::delete(schema, mutation::key(id), revision));
    }
    for batch in writes.chunks(BATCH) {
        to.write_list(batch.to_vec()).await?;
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

fn by_id(rows: Vec<StoredRecord>) -> HashMap<String, (Value, String)> {
    rows.into_iter()
        .map(|row| (row.key.hash, (row.record, row.revision)))
        .collect()
}
