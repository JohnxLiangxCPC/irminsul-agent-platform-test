//! Redacted workflow review for one isolated route. Inputs come from the
//! private worker, the scoped store and operator settings, never Studio.
use super::*;
use contracts::rollout::{NODES, NodeAck, ReleasePin, WORKFLOW, workflow_card};

pub const ACTION: &str = "promote_workflow_fixture";

pub const ROLLBACK: &str = "rollback_workflow_fixture";

pub fn is_workflow(action: &Value) -> bool {
    action == ACTION || action == ROLLBACK
}

/// A rollback names a previously activated deployment, not just a graph.
#[derive(Clone, Copy)]
pub struct Change {
    pub version: Uuid,
    pub rollback: Option<Uuid>,
}

impl From<Uuid> for Change {
    fn from(version: Uuid) -> Self {
        Self {
            version,
            rollback: None,
        }
    }
}

pub struct Target {
    pub address: SocketAddr,
    pub profile: String,
}

pub fn acknowledged(nodes: &Value, revision: i64, digest: &str) -> bool {
    let Ok(receipts) = serde_json::from_value::<Vec<NodeAck>>(nodes.clone()) else {
        return false;
    };
    revision > 0
        && receipts.len() == NODES.len()
        && NODES.iter().all(|node| {
            receipts.iter().any(|n| {
                n.node == *node && n.accepted && n.revision == revision && n.digest == digest
            })
        })
}

pub fn compare(
    scope: &ProjectScope,
    version: Uuid,
    source: &Value,
    connection: Uuid,
    target: &Target,
    active: Option<&ReleasePin>,
    rollback: Option<&ReleasePin>,
) -> Option<Review> {
    let source_connection: Uuid = serde_json::from_value(source["connection"].clone()).ok()?;
    let event: Uuid = serde_json::from_value(source["event"].clone()).ok()?;
    let digest = source["digest"].as_str()?;
    let revision = source["revision"].as_i64()?;
    if !target.address.ip().is_loopback()
        || target.address.port() == 0
        || *scope != pr::fixture_catalog().scope
        || connection.is_nil()
        || version.is_nil()
        || source["version"] != json!(version)
        || source_connection.is_nil()
        || event.is_nil()
        || source_connection == connection
        || source["profile"] != target.profile
        || !acknowledged(&source["nodes"], revision, digest)
        || !source["limits"].is_object()
        || !source["delegated"].is_boolean()
        || [digest, source["binding"].as_str()?, &target.profile]
            .iter()
            .any(|s| {
                !s.strip_prefix("sha256:").is_some_and(|hex| {
                    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
                })
            })
        || active.is_some_and(|p| p.version_id == version)
    {
        return None;
    }
    let card = workflow_card(target.address, version);
    let mut manifest = json!({"action":ACTION,"tenant":scope.tenant,"project":scope.project,
        "environment":promotion::ENV,"alias":WORKFLOW,"versionId":version,"definitionDigest":digest,
        "nodes":NODES,"cardDigest":super::digest(&card),"baseline":active,
        "testEvent":source["event"],"privateRevision":revision,"delegated":source["delegated"],
        "privateBinding":source["binding"],"limits":source["limits"],"profile":target.profile,
        "changes":[{"field":"connection","from":source["connection"],"to":connection},
            {"field":"environment","from":ENVIRONMENT,"to":promotion::ENV},
            {"field":"visibility","from":"private","to":"public"}]});
    if let Some(prior) = rollback {
        let current = active?;
        if prior.version_id != version
            || prior.digest != digest
            || prior.revision >= current.revision
            || prior.job_id == current.job_id
        {
            return None;
        }
        manifest["action"] = json!(ROLLBACK);
        manifest["rollbackOf"] = json!(prior);
    }
    Some(Review {
        digest: super::digest(&manifest),
        manifest,
        skills: vec![],
    })
}
