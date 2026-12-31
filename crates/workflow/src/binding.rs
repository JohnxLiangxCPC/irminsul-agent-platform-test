use crate::{Context, Error, Field, Graph, Input, Limits, Node, Source, graph::Shapes};
use contracts::catalog::{Catalog, Effect, ProjectScope};
use definition::content_digest;
use serde_json::Value;
use std::collections::BTreeMap;

/// Server inputs, never accepted from the author's document.
pub struct Environment<'a> {
    pub scope: &'a ProjectScope,
    pub catalog: &'a Catalog,
    pub schemas: &'a BTreeMap<(String, String), Value>,
    pub policy: &'a Policy,
}

pub struct Policy {
    pub specialist: Option<contracts::Uuid>,
    pub version: String,
    /// The project must supply a nonzero cost cap.
    pub limits: Limits,
    pub max_output_tokens: u32,
    pub max_read_bytes: usize,
    pub gates: BTreeMap<String, Gate>,
}

pub enum Gate {
    Model { alias: String },
    Read { namespace: String, tool: String },
    Decision,
    AiDecision,
}

/// Pin independently of portable definition bytes. Require a match on
/// resume, including connection, targets, policy revision and ceilings.
#[derive(PartialEq, Eq)]
pub struct Binding {
    pub definition_digest: String,
    pub deployment: Deployment,
}

#[derive(PartialEq, Eq)]
pub struct Deployment {
    pub scope: ProjectScope,
    pub connection_ref: String,
    pub policy_version: String,
    pub targets: BTreeMap<String, String>,
    pub limits: Limits,
}

pub(crate) type Pins = BTreeMap<String, String>;

impl Environment<'_> {
    fn model(&self, alias: &str, tokens: u32, limit: &Limits) -> Result<(), Error> {
        let mut matches = self.catalog.models.iter().filter(|m| m.alias == alias);
        let model = matches.next().ok_or(Error::Model)?;
        if matches.next().is_some() || tokens > model.max_output_tokens {
            return Err(Error::Model);
        }
        if tokens > self.policy.max_output_tokens || tokens > limit.max_tokens {
            return Err(Error::Budget);
        }
        Ok(())
    }

    fn tool(
        &self,
        namespace: &str,
        tool: &str,
        input: &Input,
        types: &Shapes,
        write: bool,
    ) -> Result<(String, String), Error> {
        let mut matches = self
            .catalog
            .tools
            .iter()
            .filter(|t| t.namespace == namespace && t.name == tool);
        let selected = matches.next().ok_or(Error::Tool)?;
        if matches.next().is_some()
            || selected.effect != Some(if write { Effect::Write } else { Effect::Read })
            || (write
                && (self.scope.tenant != "demo"
                    || self.scope.project != "review"
                    || self.catalog.connection_ref != "sandbox"
                    || selected.target_id != crate::fixture::WRITE_TARGET))
            || selected.target_id.trim().is_empty()
        {
            return Err(Error::Tool);
        }
        let mut schema = self
            .schemas
            .get(&(namespace.into(), tool.into()))
            .ok_or(Error::Tool)?
            .clone();
        schema.sort_all_objects();
        let bytes = serde_json::to_vec(&schema).map_err(|_| Error::Tool)?;
        let pin = content_digest(&bytes);
        if pin
            != format!(
                "sha256:{}",
                hex::encode(selected.schema_digest.ok_or(Error::Tool)?)
            )
        {
            return Err(Error::Schema);
        }
        if write && pin != crate::fixture::WRITE_SCHEMA {
            return Err(Error::Schema);
        }
        check_arguments(&schema, input, types)?;

        Ok((pin, selected.target_id.clone()))
    }

    pub(crate) fn resolve(
        &self,
        graph: &Graph,
        types: &Shapes,
    ) -> Result<(Pins, Deployment), Error> {
        if self.scope != &self.catalog.scope
            || [
                &self.scope.tenant,
                &self.scope.project,
                &self.catalog.connection_ref,
                &self.policy.version,
            ]
            .iter()
            .any(|s| s.trim().is_empty())
        {
            return Err(Error::Scope);
        }
        let request = graph.limits;
        let cap = self.policy.limits;
        let cost = cap.max_cost_units.ok_or(Error::Budget)?;
        let limits = Limits {
            max_attempts: request.max_attempts.min(cap.max_attempts),
            max_seconds: request.max_seconds.min(cap.max_seconds),
            max_tokens: request.max_tokens.min(cap.max_tokens),
            max_cost_units: Some(request.max_cost_units.unwrap_or(cost).min(cost)),
        };
        if [
            limits.max_attempts,
            limits.max_seconds,
            limits.max_tokens,
            cost,
        ]
        .contains(&0)
        {
            return Err(Error::Budget);
        }
        let mut targets = BTreeMap::new();
        let mut pins = Pins::new();
        for (id, gate) in &self.policy.gates {
            let valid = match (gate, graph.nodes.get(id)) {
                (
                    Gate::Model { alias },
                    Some(Node::Model { alias: a, .. } | Node::Skill { alias: a, .. }),
                ) => alias == a,
                (
                    Gate::Read { namespace, tool },
                    Some(Node::McpRead {
                        namespace: n,
                        tool: t,
                        ..
                    }),
                ) => namespace == n && tool == t,
                (Gate::AiDecision, Some(Node::AiDecision { .. })) => true,
                (
                    Gate::Decision,
                    Some(Node::Condition { .. } | Node::Switch { .. } | Node::AiDecision { .. }),
                ) => true,
                _ => false,
            };
            if !valid {
                return Err(Error::Gate);
            }
        }
        for (id, node) in &graph.nodes {
            match node {
                Node::Parallel { branches, .. } => {
                    for (name, branch) in branches {
                        match branch {
                            crate::Branch::Model {
                                alias,
                                max_output_tokens,
                                ..
                            } => self.model(alias, *max_output_tokens, &limits)?,
                            crate::Branch::McpRead {
                                namespace,
                                tool,
                                input,
                                max_bytes,
                            } => {
                                if *max_bytes > self.policy.max_read_bytes {
                                    return Err(Error::Budget);
                                }
                                let (pin, target) =
                                    self.tool(namespace, tool, input, types, false)?;
                                let key = format!("{id}.{name}");
                                pins.insert(key.clone(), pin);
                                targets.insert(key, target);
                            }
                        }
                    }
                }
                Node::Model {
                    alias,
                    max_output_tokens,
                    ..
                }
                | Node::Skill {
                    alias,
                    max_output_tokens,
                    ..
                } => self.model(alias, *max_output_tokens, &limits)?,
                Node::Specialist { agent, version, .. } => {
                    if agent != "pr-reviewer"
                        || *version != crate::fixture::SPECIALIST_VERSION
                        || self.policy.specialist != Some(*version)
                        || self.scope.tenant != "demo"
                        || self.scope.project != "review"
                        || self.catalog.connection_ref != "sandbox"
                    {
                        return Err(Error::Specialist);
                    }
                    targets.insert(id.clone(), version.to_string());
                }
                Node::McpRead {
                    namespace,
                    tool,
                    input,
                    ..
                }
                | Node::McpWrite {
                    namespace,
                    tool,
                    input,
                    ..
                } => {
                    let write = matches!(node, Node::McpWrite { .. });
                    if matches!(node,Node::McpRead {max_bytes,..} if *max_bytes > self.policy.max_read_bytes)
                    {
                        return Err(Error::Budget);
                    }
                    let (pin, target) = self.tool(namespace, tool, input, types, write)?;
                    pins.insert(id.clone(), pin);
                    targets.insert(id.clone(), target);
                }
                _ => {}
            }
        }
        for region in graph.loops.values() {
            if let Context::Summarize {
                alias,
                max_output_tokens,
                ..
            } = &region.context
            {
                self.model(alias, *max_output_tokens, &limits)?;
            }
        }
        Ok((
            pins,
            Deployment {
                scope: self.scope.clone(),
                connection_ref: self.catalog.connection_ref.clone(),
                policy_version: self.policy.version.clone(),
                targets,
                limits,
            },
        ))
    }
}

// Prove every possible mapped value fits the discovered schema. The first
// read-only protocol supports closed objects with flat scalar properties.
// Reject unsupported constraints instead of dropping them or resolving refs.
fn check_arguments(schema: &Value, input: &Input, types: &Shapes) -> Result<(), Error> {
    let schema: ToolSchema = serde_json::from_value(schema.clone()).map_err(|_| Error::Schema)?;
    if schema.kind != "object"
        || schema.additional_properties
        || schema.required.iter().any(|name| !input.contains_key(name))
    {
        return Err(Error::Schema);
    }
    for (name, source) in input {
        let field = match source {
            Source::From(path) => {
                let (node, key) = path.split_once('.').ok_or(Error::Mapping)?;
                types[node][key].clone()
            }
            Source::Value(v) => Field::literal(v)?,
        };
        let valid = match (schema.properties.get(name), field) {
            (Some(Parameter::Integer { minimum, maximum }), Field::Integer { min, max }) => {
                minimum.is_none_or(|lo| min >= lo) && maximum.is_none_or(|hi| max <= hi)
            }
            (Some(Parameter::String { max_length }), Field::Text { max_bytes }) => {
                max_length.is_none_or(|n| max_bytes <= n)
            }
            (Some(Parameter::String { max_length }), Field::Choice { values }) => {
                max_length.is_none_or(|n| values.iter().all(|v| v.chars().count() <= n))
            }
            (Some(Parameter::Boolean {}), Field::Boolean) => true,
            _ => false,
        };
        if !valid {
            return Err(Error::Schema);
        }
    }
    Ok(())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ToolSchema {
    #[serde(rename = "type")]
    kind: String,
    additional_properties: bool,
    #[serde(default)]
    required: Vec<String>,
    properties: BTreeMap<String, Parameter>,
}
#[derive(serde::Deserialize)]
#[serde(
    tag = "type",
    deny_unknown_fields,
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
enum Parameter {
    String {
        max_length: Option<usize>,
    },
    Boolean {},
    Integer {
        minimum: Option<i32>,
        maximum: Option<i32>,
    },
}
