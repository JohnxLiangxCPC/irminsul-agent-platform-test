use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{CompileError, SkillSelector};

pub const SCHEMA: &str = include_str!("../../../spec/schemas/agent-v1.json");

static VALIDATOR: LazyLock<jsonschema::Validator> = LazyLock::new(|| {
    let schema = serde_json::from_str(SCHEMA).expect("embedded agent schema is JSON");
    jsonschema::validator_for(&schema).expect("embedded agent schema is valid")
});

pub const PRIVATE_SCHEMA: &str = include_str!("../../../spec/schemas/agent-v1.1.json");
pub(crate) const PRIVATE_API: &str = "irminsul.celestia.dev/v1.1";

static PRIVATE_VALIDATOR: LazyLock<jsonschema::Validator> = LazyLock::new(|| {
    // Resolve all references from embedded documents. No external fetches.
    let package = include_str!("../../../spec/schemas/skill-package-v1.json");
    let registry = jsonschema::Registry::new()
        .add(
            "https://irminsul.celestia.dev/schemas/agent-v1.json",
            serde_json::from_str::<Value>(SCHEMA).unwrap(),
        )
        .unwrap()
        .add(
            "https://irminsul.celestia.dev/schemas/skill-package-v1.json",
            serde_json::from_str::<Value>(package).unwrap(),
        )
        .unwrap()
        .prepare()
        .expect("embedded schema dependencies");
    jsonschema::options()
        .with_registry(&registry)
        .with_base_uri("https://irminsul.celestia.dev/schemas/agent-v1.1.json")
        .build(&serde_json::from_str(PRIVATE_SCHEMA).unwrap())
        .expect("embedded private agent schema")
});

// Check decoded strings so quoting and YAML escapes cannot conceal credentials.
static FORBIDDEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?ix)
        :// | \bbearer\s+[a-z0-9._~+/-]+=* | \bbasic\s+[a-z0-9+/]{12,}={0,2}
        | (?:password|passwd|secret|token|api[\x20_-]?key|authorization|credential)s?["']?\s*[:=]
        | -----BEGIN\s+[^-\n]*PRIVATE\s+KEY-----
        | \b(?:sk-|gh[pousr]_|github_pat_|xox[baprs]-)[a-z0-9_-]{6,}
        | \b(?:AKIA|ASIA)[0-9A-Z]{16}\b
        | \beyJ[\w-]+\.[\w-]+\.[\w-]+
    "#,
    )
    .expect("credential pattern is valid")
});

/// Match common inline credentials and URLs in decoded author input.
pub fn sensitive_text(text: &str) -> bool {
    FORBIDDEN.is_match(text)
}

fn forbidden(value: &Value) -> bool {
    match value {
        Value::String(text) => sensitive_text(text),
        Value::Object(fields) => fields.values().any(forbidden),
        Value::Array(items) => items.iter().any(forbidden),
        _ => false,
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Agent {
    pub api_version: String,
    pub kind: String,
    pub metadata: Metadata,
    pub spec: Spec,
}

#[derive(Deserialize, Serialize)]
pub struct Metadata {
    pub name: String,
}

#[derive(Deserialize, Serialize)]
pub struct Spec {
    pub model: Model,
    pub instructions: String,
    #[serde(default)]
    pub tools: Vec<Tool>,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub memory: Memory,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(
        default,
        rename = "skillBindings",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub skill_bindings: Vec<SkillSelector>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    pub alias: String,
    #[serde(default = "default_output_tokens")]
    pub max_output_tokens: u32,
}

fn default_output_tokens() -> u32 {
    512
}

#[derive(Deserialize, Serialize, PartialOrd, Ord, PartialEq, Eq)]
pub struct Tool {
    pub namespace: String,
    pub name: String,
    pub effect: String,
}

#[derive(Deserialize, Serialize, Clone, Copy)]
#[serde(default, rename_all = "camelCase")]
pub struct Limits {
    pub max_model_calls: u32,
    pub max_tool_calls: u32,
    pub max_wall_seconds: u32,
    pub max_tool_result_bytes: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_model_calls: 3,
            max_tool_calls: 2,
            max_wall_seconds: 60,
            max_tool_result_bytes: 32768,
        }
    }
}

#[derive(Deserialize, Serialize)]
pub struct Memory {
    pub mode: String,
}

impl Default for Memory {
    fn default() -> Self {
        Self {
            mode: "task".into(),
        }
    }
}

/// Validate and normalize a draft without resolving deployment capabilities.
/// Freezing still requires compilation with a scoped catalog and project policy.
pub fn parse(input: &str) -> Result<Agent, CompileError> {
    if input.len() > 128 * 1024 {
        return Err(CompileError::InvalidDocument);
    }
    let options = serde_saphyr::options! {
        reject_unsupported_tags: true,
        reject_tagged_field_names: true,
        budget: serde_saphyr::budget! {
            max_nodes: 2048,
            max_depth: 12,
            max_documents: 1,
            max_aliases: 0,
            max_merge_keys: 0,
        },
    };
    let value: Value = serde_saphyr::from_str_with_options(input, options)
        .map_err(|_| CompileError::InvalidDocument)?;
    normalize(value)
}

pub(crate) fn normalize(value: Value) -> Result<Agent, CompileError> {
    let validator = if value["apiVersion"] == PRIVATE_API {
        &PRIVATE_VALIDATOR
    } else {
        &VALIDATOR
    };
    if !validator.is_valid(&value) {
        return Err(CompileError::InvalidDocument);
    }
    if forbidden(&value) {
        return Err(CompileError::SensitiveContent);
    }

    let mut agent: Agent =
        serde_json::from_value(value).map_err(|_| CompileError::InvalidDocument)?;
    let spec = &mut agent.spec;
    spec.instructions = spec.instructions.replace("\r\n", "\n").replace('\r', "\n");
    spec.tools.sort();
    spec.skills.sort();
    spec.skill_bindings.sort();
    if !spec.valid_selectors() {
        return Err(CompileError::InvalidDocument);
    }
    Ok(agent)
}
