//! Private management double. The project binding fixes membership independently
//! of the replies observed during rollout.
use serde::{Deserialize, Serialize};

pub const NODES: [&str; 2] = ["node-a", "node-b"];

#[derive(Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum RegistrationState {
    Registered,
    Validated,
    Pending,
}

#[derive(Deserialize, Serialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct NodeAck {
    pub node: String,
    pub revision: i64,
    pub digest: String,
    pub accepted: bool,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Registration {
    pub id: String,
    pub name: String,
    pub digest: String,
    pub status: RegistrationState,
    pub visibility: String,
    pub operation: String,
    pub revision: i64,
    pub nodes: Vec<NodeAck>,
}

/// Server-side binding forwarded only to the private Agent Gateway.
#[derive(Deserialize, Serialize, Clone, Debug, Eq, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct PreviewPin {
    pub job_id: uuid::Uuid,
    pub version_id: uuid::Uuid,
    pub registration_id: String,
    pub revision: i64,
    pub digest: String,
    pub expires_at: i64,
}

impl PreviewPin {
    pub fn name(&self) -> String {
        format!("pr-summarizer-preview-{}", self.version_id)
    }
}

/// Exact destination for the isolated target Agent Gateway check.
#[derive(Deserialize, Serialize, Clone, Debug, Eq, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ReleasePin {
    pub job_id: uuid::Uuid,
    pub version_id: uuid::Uuid,
    pub registration_id: String,
    pub revision: i64,
    pub digest: String,
}

#[derive(Deserialize, Serialize, Debug)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SmokeReceipt {
    pub task_id: String,
    pub pin: ReleasePin,
    pub completed: bool,
}

/// A separate synthetic target. Its capabilities and path are server-owned.
pub const WORKFLOW: &str = "workflow-assistant";

pub fn workflow_card(address: std::net::SocketAddr, version: uuid::Uuid) -> serde_json::Value {
    assert!(address.ip().is_loopback() && address.port() != 0);
    serde_json::json!({
        "name":WORKFLOW,"description":"Run the approved read-only workflow.","version":version,
        "supportedInterfaces":[{"url":format!("http://{address}/a2a/workflow"),
            "protocolBinding":"JSONRPC","protocolVersion":"1.0"}],
        "capabilities":{},"defaultInputModes":["text/plain"],"defaultOutputModes":["text/plain"],
        "skills":[{"id":"run-workflow","name":"Run workflow",
            "description":"Submit a structured workflow request.","tags":["workflow"]}]
    })
}
