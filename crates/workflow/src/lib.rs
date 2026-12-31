//! Pure Workflow v1 compilation and transition checks. The caller supplies a
//! fresh scoped gateway catalog and policy. No node can initiate I/O here.
mod ai;
mod binding;
pub mod fixture;
mod graph;
mod json;
mod nested;
mod parallel;
mod skills;
mod specialist;
use definition::{ResolvedSkill, SkillPin};
pub use skills::Draft;
mod transition;
mod types;

pub use binding::{Binding, Deployment, Environment, Gate, Policy};
pub use transition::*;
pub use types::*;

use contracts::catalog::ProjectScope;
use definition::content_digest;
use serde_json::{Value, json};
use std::sync::LazyLock;

pub const SCHEMA: &str = include_str!("../../../contracts/schemas/workflow-v1.json");
pub const MAX_BYTES: usize = 128 * 1024;
const RUNTIME: &str = "irminsul-workflow/v1";

static VALIDATOR: LazyLock<jsonschema::Validator> = LazyLock::new(|| {
    jsonschema::validator_for(&serde_json::from_str(SCHEMA).expect("workflow schema JSON"))
        .expect("workflow schema")
});

/// Stable diagnostics without author text, tool arguments or model output.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("invalid or unavailable child workflow")]
    Child,
    #[error("invalid parallel branch or merge")]
    Parallel,
    #[error("invalid or unavailable Skill release")]
    Skill,
    #[error("Skill requires a mapped read tool")]
    SkillTool,
    #[error("invalid workflow document")]
    Format,
    #[error("inline credentials and URLs are prohibited")]
    Sensitive,
    #[error("invalid scope or policy version")]
    Scope,
    #[error("forward graph must be connected, acyclic and have an output")]
    Graph,
    #[error("missing or incompatible field binding")]
    Mapping,
    #[error("ambiguous, unreachable or invalid decision rule")]
    Rule,
    #[error("invalid AI decision contract or review gate")]
    AiDecision,
    #[error("invalid loop boundary, exit or return")]
    Region,
    #[error("required gate missing or bypassed")]
    Gate,
    #[error("invalid context mapping or limit")]
    Context,
    #[error("unauthorized specialist or invalid delegation path")]
    Specialist,
    #[error("no eligible model")]
    Model,
    #[error("no eligible read tool")]
    Tool,
    #[error("tool input or schema pin mismatch")]
    Schema,
    #[error("invalid or exhausted budget")]
    Budget,
    #[error("invalid workflow snapshot or digest")]
    Integrity,
    #[error("invalid active path or iteration")]
    Path,
    #[error("result does not match the declared fields")]
    Result,
}

pub struct Snapshot {
    scope: ProjectScope,
    document: Document,
    shapes: graph::Shapes,
    pins: binding::Pins,
    skill_pins: Vec<SkillPin>,
    canonical: Vec<u8>,
    digest: String,
}

pub fn compile(input: &[u8], env: &Environment<'_>) -> Result<(Snapshot, Binding), Error> {
    Draft::parse(input)?.compile(env, &[])
}

fn parse(value: Value) -> Result<Document, Error> {
    if !VALIDATOR.is_valid(&value) {
        return Err(Error::Format);
    }
    if json::sensitive(&value) {
        return Err(Error::Sensitive);
    }
    let mut document: Document = serde_json::from_value(value).map_err(|_| Error::Format)?;
    for node in document.spec.nodes.values_mut() {
        if let Node::Parallel { branches, .. } = node {
            for branch in branches.values_mut() {
                if let Branch::Model { instructions, .. } = branch {
                    *instructions = instructions.replace("\r\n", "\n").replace('\r', "\n");
                }
            }
        }
        if let Node::Model { instructions, .. } = node {
            *instructions = instructions.replace("\r\n", "\n").replace('\r', "\n");
        }
    }
    Ok(document)
}

fn compile_document(
    document: Document,
    env: &Environment<'_>,
    releases: &[ResolvedSkill],
) -> Result<(Snapshot, Binding), Error> {
    let shapes = graph::validate(&document.spec, env.policy)?;
    let skill_pins = skills::resolve(&document.spec, env.scope, releases)?;
    let (pins, deployment) = env.resolve(&document.spec, &shapes)?;
    let mut content =
        json!({"runtimeCompatibility":RUNTIME,"workflow":document,"toolSchemas":pins});
    if !skill_pins.is_empty() {
        content["runtimeCompatibility"] = json!("irminsul-workflow/v1.1");
        content["skillPins"] = json!(&skill_pins);
    }
    if document
        .spec
        .nodes
        .values()
        .any(|node| matches!(node, Node::AiDecision { .. }))
    {
        content["runtimeCompatibility"] = json!("irminsul-workflow/v1.2");
    }
    if document
        .spec
        .nodes
        .values()
        .any(|node| matches!(node, Node::Wait { .. } | Node::HumanApproval { .. }))
    {
        content["runtimeCompatibility"] = json!("irminsul-workflow/v1.3");
    }
    if document
        .spec
        .nodes
        .values()
        .any(|n| matches!(n, Node::Specialist { .. }))
    {
        content["runtimeCompatibility"] = json!("irminsul-workflow/v1.4");
    }
    if document
        .spec
        .nodes
        .values()
        .any(|n| matches!(n, Node::Parallel { .. } | Node::SubWorkflow { .. }))
        || document.spec.nested()
    {
        content["runtimeCompatibility"] = json!("irminsul-workflow/v2");
    }
    content.sort_all_objects();
    let canonical = serde_json::to_vec(&content).map_err(|_| Error::Format)?;
    if canonical.len() > 2 * MAX_BYTES {
        return Err(Error::Format);
    }
    let digest = content_digest(&canonical);
    let binding = Binding {
        definition_digest: digest.clone(),
        deployment,
    };
    Ok((
        Snapshot {
            scope: env.scope.clone(),
            document,
            shapes,
            pins,
            skill_pins,
            canonical,
            digest,
        },
        binding,
    ))
}

impl Snapshot {
    pub fn delegates(&self) -> bool {
        self.document
            .spec
            .nodes
            .values()
            .any(|n| matches!(n, Node::Specialist { .. }))
    }
    pub fn skill_pins(&self) -> &[SkillPin] {
        &self.skill_pins
    }
    pub fn name(&self) -> &str {
        &self.document.metadata.name
    }
    pub fn graph(&self) -> &Graph {
        &self.document.spec
    }
    pub fn canonical(&self) -> &[u8] {
        &self.canonical
    }
    pub fn digest(&self) -> &str {
        &self.digest
    }
    pub fn fields(&self, id: &str) -> Option<&Fields> {
        self.shapes.get(id)
    }
    pub fn schema_pin(&self, id: &str) -> Option<&str> {
        self.pins.get(id).map(String::as_str)
    }

    /// Read only from scoped storage. Recompile against today's authorization
    /// and compare the entire canonical image, including runtime and tool pins.
    pub fn restore(
        bytes: &[u8],
        expected: &str,
        env: &Environment<'_>,
    ) -> Result<(Self, Binding), Error> {
        Self::restore_with_skills(bytes, expected, env, &[])
    }

    pub fn restore_with_skills(
        bytes: &[u8],
        expected: &str,
        env: &Environment<'_>,
        releases: &[ResolvedSkill],
    ) -> Result<(Self, Binding), Error> {
        if bytes.len() > 2 * MAX_BYTES || content_digest(bytes) != expected {
            return Err(Error::Integrity);
        }
        let mut value = json::decode(bytes)?;
        let graph = value.get_mut("workflow").ok_or(Error::Integrity)?.take();
        let (snapshot, binding) = compile_document(parse(graph)?, env, releases)?;
        if bytes != snapshot.canonical {
            return Err(Error::Integrity);
        }
        Ok((snapshot, binding))
    }

    /// Before each dispatch compare the current binding to the one admitted
    /// with the run. Do not silently adopt a replacement target.
    pub fn recheck(&self, env: &Environment<'_>, admitted: &Binding) -> Result<(), Error> {
        if !self.skill_pins.is_empty() {
            return Err(Error::Skill);
        }
        if self.digest != admitted.definition_digest {
            return Err(Error::Integrity);
        }
        if &self.scope != env.scope {
            return Err(Error::Scope);
        }
        let graph = self.graph();
        graph::validate(graph, env.policy)?;
        let (pins, current) = env.resolve(graph, &self.shapes)?;
        if pins != self.pins {
            return Err(Error::Schema);
        }
        if current != admitted.deployment {
            return Err(Error::Scope);
        }
        Ok(())
    }
}
