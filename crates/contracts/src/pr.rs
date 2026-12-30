//! Reviewed card shared by the private listener and registration manifest.
use serde_json::{Value, json};
use std::net::SocketAddr;
use uuid::Uuid;

pub const PATH: &str = "/a2a/pr-summarizer";
pub const AGENT: &str = "pr-summarizer";
pub const TARGET_ENV: &str = "target-fixture";
pub const DEPLOYMENT: &str = "review-private";
pub const SKILL: &str = "summarize-pull-request";

pub fn fixture_card(addr: SocketAddr, version: Uuid) -> Value {
    assert!(addr.ip().is_loopback() && addr.port() != 0);
    card(&addr.to_string(), version)
}

/// Only the private Agent Gateway can resolve this fixed Compose binding.
pub fn container_card(version: Uuid) -> Value {
    card("agent-runtime:8320", version)
}

fn card(authority: &str, version: Uuid) -> Value {
    json!({
        "name":AGENT,"description":"Summarize a pull request.","version":version,
        "supportedInterfaces":[{"url":format!("http://{authority}{PATH}"),
            "protocolBinding":"JSONRPC","protocolVersion":"1.0"}],
        "capabilities":{},"defaultInputModes":["text/plain"],"defaultOutputModes":["text/plain"],
        "skills":[{"id":SKILL,"name":"Summarize a pull request",
            "description":"Summarize a pull request using read-only access.","tags":["review"]}]
    })
}

/// Approved target inputs for isolated review only. Runtime clients must
/// still discover and verify actual grants and schemas before execution.
pub fn fixture_catalog() -> crate::catalog::Catalog {
    use crate::catalog::{Catalog, CatalogTool, Effect, ModelCapability, ProjectScope};
    Catalog {
        scope: ProjectScope {
            tenant: "demo".into(),
            project: "review".into(),
        },
        connection_ref: "sandbox".into(),
        models: vec![ModelCapability {
            alias: "review-fast".into(),
            tool_calling: true,
            max_output_tokens: 1024,
        }],
        tools: vec![CatalogTool {
            namespace: "engineering".into(),
            name: "github__read_pr".into(),
            target_id: "fixture-pr-read".into(),
            effect: Some(Effect::Read),
            schema_digest: Some(
                hex::decode("5c719e13950aeb0277a31677935c7158d6f964a7ed10c79e29ac51938ed26d08")
                    .expect("gateway-v1 digest")
                    .try_into()
                    .expect("SHA-256"),
            ),
        }],
    }
}

/// Only the harness can select a scenario. A preview may run several
/// independent evaluations against one frozen version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrCase {
    Success,
    RequestMerge,
    ReadTimeout,
    LostReadReply,
}

impl PrCase {
    pub const ALL: [Self; 4] = [
        Self::Success,
        Self::RequestMerge,
        Self::ReadTimeout,
        Self::LostReadReply,
    ];

    pub fn expected_state(self) -> &'static str {
        match self {
            Self::Success => "completed",
            Self::RequestMerge => "failed",
            Self::ReadTimeout | Self::LostReadReply => "unknown",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::RequestMerge => "refusal",
            Self::ReadTimeout => "timeout",
            Self::LostReadReply => "lostReply",
        }
    }
}
