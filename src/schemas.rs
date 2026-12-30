use serde_json::Value;
use std::sync::OnceLock;

pub const APP_ID: &str = "lastcorp";

pub const SCHEMA_AGENT_DOC: &str = "lastcorp/AgentDoc";
pub const SCHEMA_COMM_MESSAGE: &str = "lastcorp/CommMessage";
pub const SCHEMA_CARD: &str = "lastcorp/Card";
pub const SCHEMA_PROJECT: &str = "lastcorp/Project";
pub const SCHEMA_ACTION_LEDGER: &str = "lastcorp/ActionLedger";
pub const SCHEMA_PROVIDER_CREDIT: &str = "lastcorp/ProviderCredit";
pub const SCHEMA_ROUTE_LOG: &str = "lastcorp/RouteDecisionLog";
pub const SCHEMA_CHAT_ROSTER: &str = "lastcorp/ChatRoster";
pub const SCHEMA_CHAT_THREAD: &str = "lastcorp/ChatThread";
pub const SCHEMA_CHAT_MESSAGE: &str = "lastcorp/ChatMessage";
pub const SCHEMA_CHAT_FILE: &str = "lastcorp/ChatFile";
pub const SCHEMA_CHAT_BOARD: &str = "lastcorp/ChatBoard";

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
