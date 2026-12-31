//! Isolated sandbox authority shared by Studio and the private worker.
use crate::{Limits, Policy};
use contracts::{catalog::Catalog, pr};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub const SPECIALIST_VERSION: contracts::Uuid =
    contracts::Uuid::from_u128(0xe8317627353a41128ab5dfac2df5bed1);
pub const WRITE_TARGET: &str = "fixture-guide-record";
pub const WRITE_SCHEMA: &str =
    "sha256:d9e25bbf06a92ae294f4cd4f7e01cbb0f25f5c5102dab5509f70776a9754173e";

pub struct Authority {
    pub catalog: Catalog,
    pub policy: Policy,
    pub schemas: BTreeMap<(String, String), Value>,
}

impl Authority {
    pub fn fixture() -> Self {
        use contracts::catalog::{CatalogTool, Effect};
        let mut catalog = pr::fixture_catalog();
        catalog.tools.push(CatalogTool {
            namespace: "sandbox".into(),
            name: "record_guide".into(),
            target_id: WRITE_TARGET.into(),
            effect: Some(Effect::Write),
            schema_digest: Some(hex::decode(&WRITE_SCHEMA[7..]).unwrap().try_into().unwrap()),
        });
        Self {
            catalog,
            policy: Policy {
                specialist: Some(SPECIALIST_VERSION),
                version: "workflow-sandbox-v1".into(),
                limits: Limits {
                    max_cost_units: Some(100_000),
                    ..Limits::default()
                },
                max_output_tokens: 1024,
                max_read_bytes: 32768,
                gates: BTreeMap::new(),
            },
            schemas: BTreeMap::from([
                (
                    ("engineering".into(), "github__read_pr".into()),
                    json!({"type":"object","additionalProperties":false,"required":["number"],
                       "properties":{"number":{"type":"integer","minimum":1}}}),
                ),
                (
                    ("sandbox".into(), "record_guide".into()),
                    json!({"type":"object","additionalProperties":false,"required":["draft"],
                       "properties":{"draft":{"type":"string","maxLength":4096}}}),
                ),
            ]),
        }
    }
}

/// Compare the complete read-only fixture, including the actual schemas,
/// limits, model ceilings and tool destinations. The sandbox-only writer
/// and the environment-specific grant are outside this portable profile.
pub const IMAGE: &str = "irminsul/workflow-runtime:fixture-v1.4";
impl Authority {
    pub fn read_profile(&self, image: &str) -> Option<String> {
        if !self.policy.gates.is_empty() {
            return None;
        }
        let models: Vec<_> = self
            .catalog
            .models
            .iter()
            .map(|m| (&m.alias, m.max_output_tokens, m.tool_calling))
            .collect();
        let mut reads = Vec::new();
        for t in &self.catalog.tools {
            if t.effect != Some(contracts::catalog::Effect::Read) {
                continue;
            }
            let schema = self.schemas.get(&(t.namespace.clone(), t.name.clone()))?;
            reads.push((
                &t.namespace,
                &t.name,
                &t.target_id,
                t.schema_digest?,
                schema,
            ));
        }
        let mut value = json!({"image":image,"tenant":self.catalog.scope.tenant,"project":self.catalog.scope.project,
            "models":models,"reads":reads,"specialist":self.policy.specialist,"policy":self.policy.version,
            "limits":self.policy.limits,"output":self.policy.max_output_tokens,"bytes":self.policy.max_read_bytes});
        value.sort_all_objects();
        Some(definition::content_digest(value.to_string().as_bytes()))
    }
}
