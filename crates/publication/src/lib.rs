//! Build redacted, deterministic review material. This crate has no transport,
//! database, task executor or authority to approve or publish a deployment.
pub mod evaluation;
pub mod promotion;
pub mod rollout;
pub mod workflow;
use contracts::{catalog::ProjectScope, pr};
use definition::{CompileError, Policy, ResolvedSkill, Snapshot, content_digest};
use serde_json::{Value, json};
use std::net::SocketAddr;
use uuid::Uuid;

pub const ENVIRONMENT: &str = "sandbox";
pub const ACTION: &str = "register_private";
pub const ALIAS: &str = "pr-summarizer-preview";

pub struct Frozen<'a> {
    pub id: Uuid,
    pub content: &'a str,
    pub digest: &'a str,
}

pub struct Baseline<'a> {
    pub deployment: Uuid,
    pub version: Frozen<'a>,
    pub review_digest: &'a str,
}

pub struct Review {
    manifest: Value,
    digest: String,
    // Only for the target comparison within this review. Never serialized.
    skills: Vec<ResolvedSkill>,
}

impl Review {
    pub fn manifest(&self) -> &Value {
        &self.manifest
    }
    pub fn digest(&self) -> &str {
        &self.digest
    }
}

fn digest(value: &Value) -> String {
    content_digest(&serde_json::to_vec(value).expect("JSON value"))
}

/// Bind review to the exact frozen version, trusted endpoint, connection,
/// approved target, active baseline and changed fields. Never copy draft
/// instructions, tool routes, model names or credentials to the manifest.
pub fn review_fixture(
    scope: &ProjectScope,
    address: SocketAddr,
    connection: Uuid,
    version: Frozen<'_>,
    previous: Option<Baseline<'_>>,
) -> Result<Review, CompileError> {
    review_with_skills(scope, address, connection, version, previous, Vec::new())
}

pub fn review_with_skills(
    scope: &ProjectScope,
    address: SocketAddr,
    connection: Uuid,
    version: Frozen<'_>,
    previous: Option<Baseline<'_>>,
    skills: Vec<ResolvedSkill>,
) -> Result<Review, CompileError> {
    if !address.ip().is_loopback()
        || address.port() == 0
        || version.id.is_nil()
        || connection.is_nil()
    {
        return Err(CompileError::InvalidScope);
    }
    let catalog = pr::fixture_catalog();
    let snapshot = Snapshot::restore(scope, version.content, version.digest)?;
    let policy = Policy {
        allow_session: true,
        ..Policy::default()
    };
    let binding = snapshot.rebind_with_skills(scope, &catalog, &policy, &skills)?;
    let agent = &snapshot.definition().agent;
    if agent.metadata.name != pr::AGENT
        || agent.spec.skills != [pr::SKILL]
        || binding.tools.len() != 1
    {
        return Err(CompileError::InvalidDocument);
    }
    let (base, old) = match previous {
        Some(base) => {
            let previous = Snapshot::restore(scope, base.version.content, base.version.digest)?;
            let metadata = json!({"deploymentId":base.deployment,"versionId":base.version.id,
                "definitionDigest":previous.digest(),"reviewDigest":base.review_digest});
            (
                metadata,
                serde_json::to_value(&previous.definition().agent.spec).expect("typed spec"),
            )
        }
        None => (Value::Null, Value::Null),
    };
    let current = serde_json::to_value(&agent.spec).expect("typed spec");
    let changed: Vec<_> = [
        "model",
        "instructions",
        "tools",
        "limits",
        "memory",
        "skills",
        "skillBindings",
    ]
    .into_iter()
    .filter(|field| old[*field] != current[*field])
    .collect();
    let binding_digest = digest(&json!([
        connection,
        binding.connection_ref,
        binding.tools[0].target_id
    ]));
    let mut manifest = json!({
        "format":"irminsul-registration/v1","contract":"gateway-v1","action":ACTION,
        "tenant":scope.tenant,"project":scope.project,"environment":ENVIRONMENT,
        "target":pr::DEPLOYMENT,"alias":ALIAS,"visibility":"private",
        "requiredNodes":contracts::rollout::NODES,
        "versionId":version.id,"definitionDigest":snapshot.digest(),
        "bindingDigest":binding_digest,
        "sandboxInputs":promotion::sandbox_inputs(),
        "diff":{"baseline":base,"changedDefinitionFields":changed},
        "agentCard":pr::fixture_card(address,version.id),
        "registration":{"name":format!("{ALIAS}-{}",version.id),"digest":snapshot.digest()}
    });
    if agent.spec.memory.mode == "session" {
        manifest["memoryMode"] = json!("session");
    }
    manifest.sort_all_objects();
    let digest = digest(&manifest);
    Ok(Review {
        manifest,
        digest,
        skills,
    })
}
