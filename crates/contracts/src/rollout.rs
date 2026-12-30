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
