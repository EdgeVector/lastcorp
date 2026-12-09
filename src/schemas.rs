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
pub const SCHEMA_PROJECT_RUN: &str = "lastcorp/ProjectRun";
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
    SCHEMA_PROJECT_RUN,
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
