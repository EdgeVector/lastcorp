//! The action ledger and the route log keep 30 days. Nothing in LastCorp reads them; they are
//! for a person who looks into a failure afterwards. A LastDB app manifest cannot give a schema
//! an expiry, so LastCorp deletes its own old rows: once at start, then once a day.

use crate::lastdb::{LastDbClient, LastDbError};
use crate::schemas::{SCHEMA_ACTION_LEDGER, SCHEMA_ROUTE_LOG};
use crate::time_util::{inv_ts_range_key, now_epoch_ms};
use std::time::Duration;

const KEEP_MS: u64 = 30 * 24 * 3600 * 1000;
const EVERY: Duration = Duration::from_secs(24 * 3600);
const PAGE: usize = 500;

/// The logs and the one hash each of them writes under.
const LOGS: [(&str, &str); 2] = [
    (SCHEMA_ACTION_LEDGER, "GLOBAL"),
    (SCHEMA_ROUTE_LOG, "ROUTES"),
];

/// Delete the rows written more than 30 days before `now_ms`. Returns how many went.
pub async fn prune(db: &LastDbClient, now_ms: u64) -> Result<usize, LastDbError> {
    // The range key starts with the inverted time, so the old rows are the end of the hash:
    // from the key of the cutoff up to the character after the last digit.
    let start = inv_ts_range_key(now_ms.saturating_sub(KEEP_MS), "");
    let mut deleted = 0;
    for (schema, hash) in LOGS {
        loop {
            // Always the first page: the rows of the page before are gone.
            let old = db
                .read_range_bounds(schema, hash, &start, ":", PAGE)
                .await?;
            if old.is_empty() {
                break;
            }
            deleted += old.len();
            db.delete_records(schema, &old).await?;
        }
    }
    Ok(deleted)
}

/// Prune now and then once a day, for as long as `lastcorp serve` runs.
pub fn spawn(db: LastDbClient) {
    tokio::spawn(async move {
        loop {
            match prune(&db, now_epoch_ms()).await {
                Ok(0) => {}
                Ok(n) => eprintln!("lastcorp: logs: deleted {n} rows older than 30 days"),
                Err(e) => eprintln!("lastcorp: logs: {}: {}", e.code, e.message),
            }
            tokio::time::sleep(EVERY).await;
        }
    });
}
