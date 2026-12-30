//! Offline contracts for the two gateway doubles. No provider, tool server,
//! arbitrary destination, credential or network client belongs in this worker.
use contracts::{Uuid, catalog::Catalog, pr};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use workflow::{Limits, Policy};

pub struct Authority {
    pub catalog: Catalog,
    pub policy: Policy,
    pub schemas: BTreeMap<(String, String), Value>,
}

impl Authority {
    pub fn fixture() -> Self {
        Self {
            catalog: pr::fixture_catalog(),
            policy: Policy {
                version: "workflow-sandbox-v1".into(),
                limits: Limits {
                    max_cost_units: Some(100_000),
                    ..Limits::default()
                },
                max_output_tokens: 1024,
                max_read_bytes: 32768,
                gates: BTreeMap::new(),
            },
            schemas: BTreeMap::from([(
                ("engineering".into(), "github__read_pr".into()),
                json!({"type":"object","additionalProperties":false,"required":["number"],
                       "properties":{"number":{"type":"integer","minimum":1}}}),
            )]),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Call {
    Model {
        alias: String,
        instructions: String,
        fields: Value,
        max_output_tokens: u32,
    },
    Summary {
        alias: String,
        max_output_tokens: u32,
        max_bytes: usize,
    },
    Read {
        target: String,
        schema: String,
        max_bytes: usize,
    },
}

#[derive(Clone, Debug)]
pub struct Request {
    pub subject: String,
    pub task: String,
    pub run: Uuid,
    pub version: Uuid,
    pub visit: Uuid,
    pub operation: Uuid,
    pub attempt: Uuid,
    pub node: String,
    pub iteration: i32,
    pub input: Value,
    pub context: Value,
    pub call: Call,
    pub token_limit: i32,
    pub cost_limit: i64,
}

pub enum Reply {
    Result {
        bytes: Vec<u8>,
        receipt: Uuid,
        tokens: i32,
        cost: i64,
    },
    /// Authoritative timeout before acceptance. Never infer this from a lost reply.
    NotStarted,
    Denied,
    Unavailable,
    Unknown,
}

pub trait Gateways: Send + Sync + 'static {
    fn authority(&self) -> Authority;
    fn dispatch(&self, request: Request) -> impl Future<Output = Reply> + Send;
    fn cancel(&self, operation: Uuid);
    fn alarm(&self) {
        eprintln!("workflow evidence unavailable")
    }
}

/// Isolated, deterministic PR and guide fixtures for the opt-in image.
/// Unsupported operations stop here. Only the fixture gateway owns answers.
pub struct Sandbox;
impl Gateways for Sandbox {
    fn authority(&self) -> Authority {
        Authority::fixture()
    }
    fn cancel(&self, _: Uuid) {} // Both doubles complete synchronously.
    async fn dispatch(&self, r: Request) -> Reply {
        if r.subject != "alice" || r.task.is_empty() {
            return Reply::Denied;
        }
        let (value, tokens) = match &r.call {
            Call::Read { target, schema, .. }
                if target == "fixture-pr-read"
                    && schema
                        == "sha256:5c719e13950aeb0277a31677935c7158d6f964a7ed10c79e29ac51938ed26d08" =>
            {
                (
                    json!({"text":if r.input["number"]==123 {"retry change"}else{"docs"}}),
                    0,
                )
            }
            Call::Summary { alias, .. } if alias == "review-fast" => {
                (json!("Review the recovery steps."), 12)
            }
            Call::Model { alias, .. } if alias == "review-fast" => (
                match r.node.as_str() {
                    "risk" => {
                        json!({"level":if r.input["diff"]=="retry change" {"high"}else{"low"},"report":"Synthetic PR report"})
                    }
                    "research" => json!({"notes":"Check the previous deployment."}),
                    "writer" => json!({"draft":format!("Recovery guide {}",r.iteration)}),
                    "review" => {
                        json!({"score":match r.iteration {1=>65,2=>82,_=>95},"feedback":"Verify rollback."})
                    }
                    _ => return Reply::Denied,
                },
                32,
            ),
            _ => return Reply::Denied,
        };
        Reply::Result {
            bytes: value.to_string().into_bytes(),
            receipt: r.attempt,
            tokens,
            cost: i64::from(tokens.max(1)),
        }
    }
}
