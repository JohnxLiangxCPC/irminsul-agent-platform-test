//! Isolated sandbox authority shared by Studio and the private worker.
use crate::{Limits, Policy};
use contracts::{catalog::Catalog, pr};
use serde_json::{Value, json};
use std::collections::BTreeMap;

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
