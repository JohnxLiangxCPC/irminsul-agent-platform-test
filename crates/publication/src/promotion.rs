//! Compare two separately scoped fixture bindings. The caller supplies the
//! server's current target, never a manifest, endpoint or catalog from Studio.
use super::*;
use contracts::catalog::{Catalog, Effect};

pub const ENV: &str = pr::TARGET_ENV;
pub const TARGET: &str = "review-public";
pub const PROMOTE: &str = "promote_fixture";
pub const ROLLBACK: &str = "rollback_fixture";
const IMAGE: &str = "irminsul/agent-runtime:fixture-v1";

pub struct FixtureTarget {
    pub address: SocketAddr,
    pub image: String,
    pub catalog: Catalog,
    pub policy: Policy,
}

impl FixtureTarget {
    pub fn new(address: SocketAddr) -> Self {
        let mut catalog = pr::fixture_catalog();
        catalog.connection_ref = ENV.into();
        Self {
            address,
            image: IMAGE.into(),
            catalog,
            policy: Policy::default(),
        }
    }
}

// Pin the synthetic image identifier and grant ceilings at private review.
// The fixture has a single model and one read grant. A later catalog change
// must not silently rewrite the evidence for an earlier deployment.
pub(super) fn sandbox_inputs() -> Value {
    let catalog = pr::fixture_catalog();
    let model = &catalog.models[0];
    json!({"image":content_digest(IMAGE.as_bytes()),"output":model.max_output_tokens,
        "toolCalling":model.tool_calling,"limits":Policy::default().limits,
        "maxOutput":Policy::default().max_output_tokens})
}

pub struct Evidence<'a> {
    /// Server-owned case results. Only projects outside W01 omit the gate.
    pub evaluation: Option<Value>,
    pub source: Uuid,
    pub test_event: Option<Uuid>,
    pub revision: Option<i64>,
    pub review: &'a Review,
    pub rollback_of: Option<Uuid>,
    pub active: Option<(Uuid, Uuid, String, String)>,
}

pub fn compare(
    scope: &ProjectScope,
    version: Frozen<'_>,
    evidence: Evidence<'_>,
    connection: Uuid,
    target: &FixtureTarget,
) -> Result<Review, CompileError> {
    if target.catalog.scope != *scope
        || target.catalog.connection_ref != ENV
        || connection.is_nil()
        || !target.address.ip().is_loopback()
        || target.address.port() == 0
    {
        return Err(CompileError::InvalidScope);
    }
    let snapshot = Snapshot::restore(scope, version.content, version.digest)?;
    let def = snapshot.definition();
    let source = evidence.review.manifest();
    if source["versionId"] != json!(version.id)
        || source["definitionDigest"] != snapshot.digest()
        || source["action"] != ACTION
        || def.tool_schemas.len() != 1
    {
        return Err(CompileError::InvalidDocument);
    }
    let tested = &source["sandboxInputs"];
    let catalog = &target.catalog;
    let pin = &def.tool_schemas[0];
    let tools: Vec<_> = catalog
        .tools
        .iter()
        .filter(|t| t.namespace == pin.namespace && t.name == pin.name)
        .collect();
    let tool = match tools.as_slice() {
        [tool] => Some(*tool),
        _ => None,
    };
    let models: Vec<_> = catalog
        .models
        .iter()
        .filter(|m| m.alias == def.agent.spec.model.alias)
        .collect();
    let model = match models.as_slice() {
        [model] => Some(*model),
        _ => None,
    };
    let schema = tool
        .and_then(|t| t.schema_digest)
        .map(|s| format!("sha256:{}", hex::encode(s)));
    let image = content_digest(target.image.as_bytes());
    let binding = digest(&json!([connection, ENV, tool.map(|t| &t.target_id)]));
    let mut rows = Vec::new();
    let mut row = |field: &str, before: Value, after: Value, allow_change: bool| {
        let status = if before == after {
            "same"
        } else if allow_change {
            "changed"
        } else {
            "retest"
        };
        rows.push(json!({"field":field,"sandbox":before,"target":after,"status":status}));
    };
    row("environment", json!(ENVIRONMENT), json!(ENV), true);
    row("deployment", json!(pr::DEPLOYMENT), json!(TARGET), true);
    row("alias", json!(ALIAS), json!(pr::AGENT), true);
    row(
        "definition",
        json!(snapshot.digest()),
        json!(version.digest),
        false,
    );
    row(
        "binding",
        source["bindingDigest"].clone(),
        json!(binding),
        true,
    );
    row(
        "endpoint",
        json!(digest(
            &source["agentCard"]["supportedInterfaces"][0]["url"]
        )),
        json!(digest(
            &pr::fixture_card(target.address, version.id)["supportedInterfaces"][0]["url"]
        )),
        true,
    );
    row("runtimeImage", tested["image"].clone(), json!(image), false);
    row("schema", json!(pin.schema_digest), json!(schema), false);
    row(
        "toolTarget",
        json!(content_digest(
            pr::fixture_catalog().tools[0].target_id.as_bytes()
        )),
        json!(tool.map(|t| content_digest(t.target_id.as_bytes()))),
        false,
    );
    row(
        "permission",
        json!("read"),
        json!(tool.map(|t| match t.effect {
            Some(Effect::Read) => "read",
            Some(Effect::Write) => "write",
            None => "unknown",
        })),
        false,
    );
    row(
        "toolCalling",
        tested["toolCalling"].clone(),
        json!(model.map(|m| m.tool_calling)),
        false,
    );
    row(
        "modelOutput",
        tested["output"].clone(),
        json!(model.map(|m| m.max_output_tokens)),
        false,
    );
    row(
        "maxOutput",
        tested["maxOutput"].clone(),
        json!(target.policy.max_output_tokens),
        false,
    );
    row(
        "limits",
        tested["limits"].clone(),
        json!(target.policy.limits),
        false,
    );
    let mode = &def.agent.spec.memory.mode;
    row(
        "memory",
        json!(mode),
        json!(if mode == "session" {
            "disabled"
        } else {
            "task"
        }),
        false,
    );

    if let Some(cases) = &evidence.evaluation {
        for case in pr::PrCase::ALL {
            let name = case.name();
            let entry = &cases[name];
            let status = match (entry["reason"].as_str(), entry["step"].as_i64()) {
                (Some("passed"), None) if entry["event"].is_string() => "passed".to_owned(),
                (Some(reason), Some(n)) => format!("{reason}@{n}"),
                _ => "missing".to_owned(),
            };
            row(
                &format!("evaluation.{name}"),
                json!(status),
                json!("passed"),
                false,
            );
        }
    }
    let eligible = evidence.test_event.is_some()
        && evidence.revision.is_some()
        && rows.iter().all(|r| r["status"] != "retest")
        && snapshot.rebind(scope, catalog, &target.policy).is_ok();
    let mut manifest = json!({
        "format":"irminsul-promotion/v1","action":PROMOTE,"visibility":"public",
        "tenant":scope.tenant,"project":scope.project,"environment":ENV,"target":TARGET,"alias":pr::AGENT,
        "versionId":version.id,"definitionDigest":version.digest,"bindingDigest":binding,
        "sourcePreview":evidence.source,"sourceReview":evidence.review.digest(),
        "sourceRevision":evidence.revision,"testEvent":evidence.test_event,
        "baseline":evidence.active.map(|(id,version,definition,review)|json!({
            "deploymentId":id,"versionId":version,"definitionDigest":definition,"reviewDigest":review})),
        "requiredNodes":contracts::rollout::NODES,"checks":rows,"eligible":eligible
    });
    if let Some(cases) = evidence.evaluation {
        manifest["evaluationDigest"] = json!(digest(&json!([evaluation::PROFILE, cases])));
    }
    if let Some(job) = evidence.rollback_of {
        manifest["action"] = json!(ROLLBACK);
        manifest["rollbackOf"] = json!(job);
    }
    manifest.sort_all_objects();
    Ok(Review {
        digest: digest(&manifest),
        manifest,
    })
}
