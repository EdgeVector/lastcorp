//! Execution authority follows the native team relationship, not model input.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentRole {
    #[default]
    Orchestrator,
    Worker,
}

impl AgentRole {
    pub fn for_parent(parent: Option<&str>) -> Self {
        if parent.is_none() {
            Self::Orchestrator
        } else {
            Self::Worker
        }
    }

    pub fn is_orchestrator(self) -> bool {
        self == Self::Orchestrator
    }
}
