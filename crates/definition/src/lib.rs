//! Compile an agent using an authorized, project-scoped catalog snapshot.
//! No credential, network client or deployment address is needed.

mod agent;
mod skills;

pub use skills::{ResolvedSkill, SkillPin, SkillSelector};

pub use agent::{Agent, Limits, Memory, Metadata, Model, PRIVATE_SCHEMA, SCHEMA, Spec, Tool};
pub use agent::{parse as parse_draft, sensitive_text};
use contracts::catalog::{Catalog, Effect, ProjectScope};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Safe to report to callers. Never include the draft or catalog in diagnostics.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum CompileError {
    #[error("invalid agent definition")]
    InvalidDocument,
    #[error("inline credential or URL is prohibited")]
    SensitiveContent,
    #[error("invalid project binding")]
    InvalidScope,
    #[error("requested limits exceed policy")]
    LimitsExceeded,
    #[error("model or requested capability unavailable")]
    ModelUnavailable,
    #[error("tool not uniquely authorized with a matching effect and schema")]
    ToolUnavailable,
    #[error("tool schema changed since compilation")]
    SchemaChanged,
    #[error("exact active Skill release required")]
    SkillUnavailable,
}

/// Trusted project ceilings. The sandbox defaults match the initial example.
pub struct Policy {
    pub allow_session: bool,
    pub max_output_tokens: u32,
    pub limits: Limits,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            allow_session: false,
            max_output_tokens: 512,
            limits: Limits::default(),
        }
    }
}

impl Policy {
    fn validate(&self, spec: &Spec) -> Result<(), CompileError> {
        match spec.memory.mode.as_str() {
            "task" => (),
            "session" if self.allow_session => (),
            _ => return Err(CompileError::InvalidDocument),
        }
        let limits = spec.limits;
        if spec.model.max_output_tokens > self.max_output_tokens
            || limits.max_model_calls > self.limits.max_model_calls
            || limits.max_tool_calls > self.limits.max_tool_calls
            || limits.max_wall_seconds > self.limits.max_wall_seconds
            || limits.max_tool_result_bytes > self.limits.max_tool_result_bytes
            || (!spec.tools.is_empty() && limits.max_tool_calls == 0)
        {
            return Err(CompileError::LimitsExceeded);
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ToolPin {
    pub namespace: String,
    pub name: String,
    pub schema_digest: String,
}

/// Stable V1 field order. The serialized content is the entire digest input.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Definition {
    pub agent: Agent,
    pub instruction_revision: String,
    pub runtime_compatibility: String,
    pub tool_schemas: Vec<ToolPin>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skill_pins: Vec<SkillPin>,
}

pub struct Snapshot {
    scope: ProjectScope,
    definition: Definition,
    digest: String,
}

impl Snapshot {
    /// Restore only canonical frozen bytes read under the supplied project scope.
    /// A fresh catalog rebind is still required before use.
    pub fn restore(
        scope: &ProjectScope,
        content: &str,
        expected: &str,
    ) -> Result<Self, CompileError> {
        let mut definition: Definition =
            serde_json::from_str(content).map_err(|_| CompileError::InvalidDocument)?;
        let digest = content_digest(content.as_bytes());
        definition.agent = agent::normalize(
            serde_json::to_value(&definition.agent).map_err(|_| CompileError::InvalidDocument)?,
        )?;
        let spec = &definition.agent.spec;
        if digest != expected
            || definition.runtime_compatibility != compatibility(spec)
            || !spec.matches_pins(&definition.skill_pins)
            || definition.instruction_revision
                != content_digest(definition.agent.spec.instructions.as_bytes())
            || serde_json::to_string(&definition).map_err(|_| CompileError::InvalidDocument)?
                != content
        {
            return Err(CompileError::InvalidDocument);
        }
        Ok(Self {
            scope: scope.clone(),
            definition,
            digest,
        })
    }

    pub fn definition(&self) -> &Definition {
        &self.definition
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    /// Recheck grants against a fresh target catalog before every promotion.
    pub fn rebind(
        &self,
        scope: &ProjectScope,
        catalog: &Catalog,
        policy: &Policy,
    ) -> Result<Binding, CompileError> {
        self.rebind_with_skills(scope, catalog, policy, &[])
    }

    /// Re-evaluate an exact set of current releases without changing the
    /// frozen definition. The caller supplies verified registry records.
    pub fn rebind_with_skills(
        &self,
        scope: &ProjectScope,
        catalog: &Catalog,
        policy: &Policy,
        releases: &[ResolvedSkill],
    ) -> Result<Binding, CompileError> {
        if scope != &self.scope {
            return Err(CompileError::InvalidScope);
        }
        if self.definition.agent.spec.check_skills(scope, releases)? != self.definition.skill_pins {
            return Err(CompileError::SkillUnavailable);
        }
        let (pins, binding) = resolve(&self.definition.agent.spec, scope, catalog, policy)?;
        if pins != self.definition.tool_schemas {
            return Err(CompileError::SchemaChanged);
        }
        Ok(binding)
    }
}

/// Private deployment data. Keep separate from the frozen content and public card.
pub struct Binding {
    pub scope: ProjectScope,
    pub connection_ref: String,
    pub model_alias: String,
    pub tools: Vec<ResolvedTarget>,
}

pub struct ResolvedTarget {
    pub namespace: String,
    pub name: String,
    pub target_id: String,
}

pub fn compile(
    input: &str,
    scope: &ProjectScope,
    catalog: &Catalog,
    policy: &Policy,
) -> Result<(Snapshot, Binding), CompileError> {
    compile_with_skills(input, scope, catalog, policy, &[])
}

fn compatibility(spec: &Spec) -> &'static str {
    if spec.skill_bindings.is_empty() {
        "irminsul-runtime/v1"
    } else {
        "irminsul-runtime/v1.1"
    }
}

pub fn compile_with_skills(
    input: &str,
    scope: &ProjectScope,
    catalog: &Catalog,
    policy: &Policy,
    releases: &[ResolvedSkill],
) -> Result<(Snapshot, Binding), CompileError> {
    let agent = agent::parse(input)?;
    let skill_pins = agent.spec.check_skills(scope, releases)?;
    let (tool_schemas, binding) = resolve(&agent.spec, scope, catalog, policy)?;
    let definition = Definition {
        instruction_revision: content_digest(agent.spec.instructions.as_bytes()),
        runtime_compatibility: compatibility(&agent.spec).into(),
        skill_pins,
        tool_schemas,
        agent,
    };
    let bytes = serde_json::to_vec(&definition).expect("definition contains only JSON data");
    let snapshot = Snapshot {
        scope: scope.clone(),
        definition,
        digest: content_digest(&bytes),
    };
    Ok((snapshot, binding))
}

/// Return the V1 digest for the exact serialized content bytes.
pub fn content_digest(bytes: &[u8]) -> String {
    digest_string(&Sha256::digest(bytes))
}

fn digest_string(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut result = String::from("sha256:");
    for byte in bytes {
        write!(result, "{byte:02x}").expect("writing to a string");
    }
    result
}

fn unique<T>(mut matches: impl Iterator<Item = T>) -> Option<T> {
    let found = matches.next()?;
    matches.next().is_none().then_some(found)
}

fn resolve(
    spec: &Spec,
    scope: &ProjectScope,
    catalog: &Catalog,
    policy: &Policy,
) -> Result<(Vec<ToolPin>, Binding), CompileError> {
    if scope != &catalog.scope
        || scope.tenant.trim().is_empty()
        || scope.project.trim().is_empty()
        || catalog.connection_ref.trim().is_empty()
    {
        return Err(CompileError::InvalidScope);
    }
    policy.validate(spec)?;
    let model = unique(
        catalog
            .models
            .iter()
            .filter(|m| m.alias == spec.model.alias),
    )
    .ok_or(CompileError::ModelUnavailable)?;
    if (!model.tool_calling && !spec.tools.is_empty())
        || spec.model.max_output_tokens > model.max_output_tokens
    {
        return Err(CompileError::ModelUnavailable);
    }

    let mut binding = Binding {
        scope: scope.clone(),
        connection_ref: catalog.connection_ref.clone(),
        model_alias: model.alias.clone(),
        tools: Vec::new(),
    };
    let mut pins = Vec::new();
    for requested in &spec.tools {
        let tool = unique(
            catalog
                .tools
                .iter()
                .filter(|t| t.namespace == requested.namespace && t.name == requested.name),
        )
        .ok_or(CompileError::ToolUnavailable)?;
        if requested.effect != "read"
            || tool.effect != Some(Effect::Read)
            || tool.target_id.trim().is_empty()
        {
            return Err(CompileError::ToolUnavailable);
        }
        let digest = tool.schema_digest.ok_or(CompileError::ToolUnavailable)?;
        pins.push(ToolPin {
            namespace: tool.namespace.clone(),
            name: tool.name.clone(),
            schema_digest: digest_string(&digest),
        });
        binding.tools.push(ResolvedTarget {
            namespace: tool.namespace.clone(),
            name: tool.name.clone(),
            target_id: tool.target_id.clone(),
        });
    }
    Ok((pins, binding))
}
