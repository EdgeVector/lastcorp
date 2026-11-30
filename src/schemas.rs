use crate::lastdb::{LastDbClient, LastDbError};
use serde_json::Value;
use std::sync::OnceLock;

pub const APP_ID: &str = "lastcorp";

pub const SCHEMA_AGENT_REGISTRY: &str = "lastcorp/AgentRegistry";
pub const SCHEMA_AGENT_STATE: &str = "lastcorp/AgentState";
pub const SCHEMA_AGENT_DOC: &str = "lastcorp/AgentDoc";
pub const SCHEMA_COMM_MESSAGE: &str = "lastcorp/CommMessage";
pub const SCHEMA_WORK_ITEM: &str = "lastcorp/WorkItem";
pub const SCHEMA_ACTION_LEDGER: &str = "lastcorp/ActionLedger";
pub const SCHEMA_DAILY_DIGEST: &str = "lastcorp/DailyDigest";
pub const SCHEMA_COMPANY_CONFIG: &str = "lastcorp/CompanyConfig";
pub const SCHEMA_PROVIDER_CREDIT: &str = "lastcorp/ProviderCredit";
pub const SCHEMA_ROUTE_LOG: &str = "lastcorp/RouteDecisionLog";
pub const SCHEMA_WORKER_RUN: &str = "lastcorp/WorkerRun";

pub const ALL_CORP_SCHEMAS: &[&str] = &[
    SCHEMA_AGENT_REGISTRY,
    SCHEMA_AGENT_STATE,
    SCHEMA_AGENT_DOC,
    SCHEMA_COMM_MESSAGE,
    SCHEMA_WORK_ITEM,
    SCHEMA_ACTION_LEDGER,
    SCHEMA_DAILY_DIGEST,
    SCHEMA_COMPANY_CONFIG,
    SCHEMA_PROVIDER_CREDIT,
    SCHEMA_ROUTE_LOG,
    SCHEMA_WORKER_RUN,
];

fn manifest() -> &'static Value {
    static MANIFEST: OnceLock<Value> = OnceLock::new();
    MANIFEST.get_or_init(|| {
        let parsed: Value = serde_json::from_str(include_str!("../lastdb-app.json"))
            .expect("lastdb-app.json must parse as valid JSON");
        assert_eq!(
            parsed["app_id"], APP_ID,
            "lastdb-app.json app_id must equal lastcorp"
        );
        parsed
    })
}

/// Complete typed schema declarations from `lastdb-app.json`.
pub fn all() -> Vec<Value> {
    manifest()["schemas"]
        .as_array()
        .expect("lastdb-app.json must contain a schemas array")
        .to_vec()
}

/// When running via `lastdb app install`, the installer places the schemas from
/// `lastdb-app.json`. When running directly from a local checkout without `LASTDB_APP`,
/// declare them on the owner socket so standalone local runs work out of the box.
pub async fn declare_all_schemas(client: &LastDbClient) -> Result<(), LastDbError> {
    if std::env::var("LASTDB_APP")
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
    {
        return Ok(());
    }
    for mut schema in all() {
        if let Some(short_name) = schema.get("name").and_then(Value::as_str).map(String::from) {
            if !short_name.contains('/') {
                schema["name"] = serde_json::json!(format!("{}/{}", APP_ID, short_name));
            }
        }
        client.declare_schema(APP_ID, schema).await?;
    }
    Ok(())
}
