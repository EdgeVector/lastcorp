//! This app's own identity, read from its installed manifest: its app ID, source repository
//! and declared dependencies. No other app or repository is named here.

use serde_json::Value;

const SELF_MANIFEST_FALLBACK: &str = include_str!("../lastdb-app.json");

pub fn self_app_id() -> &'static str {
    "lastcorp"
}

fn self_manifest_value() -> Value {
    let candidates = [
        crate::config_env::app_source_root().join("lastdb-app.json"),
        crate::config_env::lastdb_apps_root()
            .join(self_app_id())
            .join("current/source/lastdb-app.json"),
    ];
    for p in candidates {
        if let Ok(raw) = std::fs::read_to_string(&p) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                return val;
            }
        }
    }
    serde_json::from_str::<Value>(SELF_MANIFEST_FALLBACK).unwrap_or(Value::Null)
}

pub fn self_declared_dependencies() -> Vec<String> {
    let val = self_manifest_value();
    let Some(obj) = val.get("dependencies").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut deps: Vec<String> = obj.keys().map(|k| k.trim().to_string()).collect();
    deps.sort();
    deps
}

/// Versioned receipts separate the format from the release. Earlier receipts
/// stored the app release directly as a string in `version`.
pub(crate) fn receipt_app_version(receipt: &Value) -> Option<&str> {
    match &receipt["version"] {
        Value::String(version) => Some(version.as_str()),
        value if value.as_u64() == Some(1) => receipt["app_version"].as_str(),
        _ => None,
    }
    .filter(|version| !version.is_empty())
}

pub(crate) fn pinned_receipt(receipt: &Value) -> bool {
    let key = match &receipt["version"] {
        Value::String(_) => receipt["trust"]
            .as_str()
            .and_then(|s| s.strip_prefix("pinned:")),
        value if value.as_u64() == Some(1) && receipt["trust"] == "pinned" => {
            receipt["trust_key"].as_str()
        }
        _ => None,
    };
    key.is_some_and(|s| !s.trim().is_empty())
}
