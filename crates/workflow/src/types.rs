use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub type Fields = BTreeMap<String, Field>;
pub type Input = BTreeMap<String, Source>;
pub type Record = BTreeMap<String, Value>;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Document {
    pub api_version: String,
    pub kind: String,
    pub metadata: Metadata,
    pub spec: Graph,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Metadata {
    pub name: String,
}

#[derive(Deserialize, Serialize)]
pub struct Graph {
    pub entry: String,
    pub output: Fields,
    pub nodes: BTreeMap<String, Node>,
    #[serde(default)]
    pub gates: BTreeSet<String>,
    #[serde(default)]
    pub loops: BTreeMap<String, Region>,
    #[serde(default)]
    pub limits: Limits,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct Limits {
    pub max_attempts: u32,
    pub max_seconds: u32,
    pub max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_cost_units: Option<u32>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_attempts: 100,
            max_seconds: 600,
            max_tokens: 100_000,
            max_cost_units: None,
        }
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Retry {
    pub max_attempts: u32,
    pub backoff_ms: u32,
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            max_attempts: 1,
            backoff_ms: 1000,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Field {
    Text { max_bytes: usize },
    Integer { min: i32, max: i32 },
    Boolean,
    Choice { values: BTreeSet<String> },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Source {
    From(String),
    Value(Value),
}

#[derive(Deserialize, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Node {
    SubWorkflow {
        version: contracts::Uuid,
        digest: String,
        input: Input,
        fields: Fields,
        next: String,
    },
    Parallel {
        branches: BTreeMap<String, Branch>,
        merge: Merge,
        next: String,
    },
    Input {
        fields: Fields,
        next: String,
    },
    Map {
        input: Input,
        next: String,
    },
    Model {
        alias: String,
        instructions: String,
        input: Input,
        fields: Fields,
        next: String,
        #[serde(default = "output_tokens")]
        max_output_tokens: u32,
        #[serde(default)]
        retry: Retry,
    },
    Skill {
        binding: definition::SkillSelector,
        alias: String,
        input: Input,
        fields: Fields,
        next: String,
        #[serde(default = "output_tokens")]
        max_output_tokens: u32,
        #[serde(default)]
        retry: Retry,
    },
    Specialist {
        agent: String,
        version: contracts::Uuid,
        input: Input,
        next: String,
    },
    McpRead {
        namespace: String,
        tool: String,
        input: Input,
        next: String,
        #[serde(default = "read_bytes")]
        max_bytes: usize,
        #[serde(default)]
        retry: Retry,
    },
    Condition {
        source: String,
        equals: Value,
        then: Edge,
        otherwise: Edge,
    },
    Switch {
        source: String,
        rules: Vec<Rule>,
        default: Edge,
    },
    AiDecision {
        source: String,
        routes: AiRoutes,
    },
    Wait {
        seconds: u32,
        next: String,
    },
    HumanApproval {
        input: Input,
        timeout_seconds: u32,
        on_return: Edge,
        next: String,
    },
    McpWrite {
        namespace: String,
        tool: String,
        input: Input,
        next: String,
    },
    HumanReview {
        input: Input,
    },
    Output {
        input: Input,
    },
}

#[derive(Deserialize, Serialize)]
pub struct AiRoutes {
    pub approve: Edge,
    pub revise: Edge,
    pub research: Edge,
    pub escalate: Edge,
}

/// Branches are independent leaves. They cannot route, retry, write or
/// consume a sibling's result. Only the explicit join can leave the fork.
#[derive(Deserialize, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Branch {
    Model {
        alias: String,
        instructions: String,
        input: Input,
        fields: Fields,
        #[serde(default = "output_tokens")]
        max_output_tokens: u32,
    },
    McpRead {
        namespace: String,
        tool: String,
        input: Input,
        #[serde(default = "read_bytes")]
        max_bytes: usize,
    },
}

#[derive(Deserialize, Serialize)]
pub struct Merge {
    pub mode: MergeMode,
    pub fields: BTreeMap<String, String>,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MergeMode {
    All,
}

fn output_tokens() -> u32 {
    512
}
fn read_bytes() -> usize {
    32768
}

#[derive(Deserialize, Serialize)]
pub struct Rule {
    pub id: String,
    pub test: Predicate,
    pub action: Edge,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Predicate {
    Equals(Value),
    Range { min: i32, max: i32 },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Edge {
    Next(String),
    Reenter(String),
    Outcome(Hold),
}

#[derive(Deserialize, Serialize)]
pub enum Hold {
    #[serde(rename = "review_required")]
    ReviewRequired,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Region {
    pub entry: String,
    pub members: BTreeSet<String>,
    pub exit: String,
    pub returns: BTreeMap<String, Return>,
    pub on_limit: Hold,
    #[serde(default = "iterations")]
    pub max_iterations: u32,
    #[serde(default = "stalled")]
    pub max_stalled: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<String>,
    #[serde(default)]
    pub context: Context,
}

fn iterations() -> u32 {
    5
}
fn stalled() -> u32 {
    3
}

#[derive(Deserialize, Serialize)]
pub struct Return {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub carry: BTreeMap<String, String>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(
    tag = "mode",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Context {
    #[default]
    Feedback,
    Reset,
    Replace,
    Append {
        max_entries: usize,
        max_bytes: usize,
        overflow: Overflow,
    },
    Summarize {
        alias: String,
        max_output_tokens: u32,
        max_bytes: usize,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Overflow {
    DropOldest,
    ReviewRequired,
}

impl Node {
    pub fn next(&self) -> Option<&str> {
        match self {
            Self::Input { next, .. }
            | Self::SubWorkflow { next, .. }
            | Self::Parallel { next, .. }
            | Self::Map { next, .. }
            | Self::Model { next, .. }
            | Self::Skill { next, .. }
            | Self::Wait { next, .. }
            | Self::HumanApproval { next, .. }
            | Self::McpWrite { next, .. }
            | Self::Specialist { next, .. }
            | Self::McpRead { next, .. } => Some(next),
            _ => None,
        }
    }

    pub fn input(&self) -> Option<&Input> {
        match self {
            Self::Map { input, .. }
            | Self::SubWorkflow { input, .. }
            | Self::Model { input, .. }
            | Self::Skill { input, .. }
            | Self::HumanApproval { input, .. }
            | Self::McpWrite { input, .. }
            | Self::Specialist { input, .. }
            | Self::McpRead { input, .. }
            | Self::HumanReview { input }
            | Self::Output { input } => Some(input),
            _ => None,
        }
    }

    pub(crate) fn edges(&self) -> Vec<&Edge> {
        match self {
            Self::Condition {
                then, otherwise, ..
            } => vec![then, otherwise],
            Self::HumanApproval { on_return, .. } => vec![on_return],
            Self::AiDecision { routes, .. } => vec![
                &routes.approve,
                &routes.revise,
                &routes.research,
                &routes.escalate,
            ],
            Self::Switch { rules, default, .. } => {
                rules.iter().map(|r| &r.action).chain([default]).collect()
            }
            _ => vec![],
        }
    }
}
