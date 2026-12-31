//! Pure, single-step decisions. The worker supplies only the authorized
//! active prefix of a run. History and the durable cursor belong to storage.
use crate::{Context, Edge, Error, Fields, Node, Record, Snapshot, Source, json};
use contracts::Uuid;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub struct Visit {
    pub id: Uuid,
    pub node: String,
    pub output: Record,
}

/// One shared counter per run and region, regardless of the return target.
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Counter {
    pub iteration: u32,
    pub best: Option<i32>,
    pub stalled: u32,
}
impl Default for Counter {
    fn default() -> Self {
        Self {
            iteration: 1,
            best: None,
            stalled: 0,
        }
    }
}

#[derive(PartialEq, Eq, Debug)]
pub enum Reason {
    DefaultHold,
    Escalation,
    Iterations,
    NoImprovement,
}

pub struct Decision<'a> {
    pub rule: &'a str,
    pub action: Action<'a>,
}

pub enum Action<'a> {
    Next(&'a str),
    Review(Reason),
    Reenter(ReturnPlan<'a>),
}

/// Keep only path[..keep] when committing the new visit. Only projected
/// fields enter working context, never the entire superseded step output.
pub struct ReturnPlan<'a> {
    pub region: &'a str,
    pub edge: &'a str,
    pub to: &'a str,
    pub keep: usize,
    pub counter: Counter,
    pub context: &'a Context,
    pub fields: BTreeMap<String, Carried>,
}

pub struct Carried {
    pub source_visit: Uuid,
    pub value: Value,
}

fn lookup<'a>(path: &'a [Visit], reference: &str) -> Result<(Uuid, &'a Value), Error> {
    let (node, field) = reference.split_once('.').ok_or(Error::Mapping)?;
    let visit = path.iter().find(|v| v.node == node).ok_or(Error::Path)?;
    Ok((visit.id, visit.output.get(field).ok_or(Error::Mapping)?))
}

pub(crate) fn check(fields: &Fields, output: &Record) -> Result<(), Error> {
    if fields.len() != output.len()
        || fields
            .iter()
            .any(|(name, f)| !output.get(name).is_some_and(|v| f.accepts(v)))
    {
        return Err(Error::Result);
    }
    Ok(())
}

fn project(node: &Node, path: &[Visit]) -> Result<Record, Error> {
    project_input(node.input().ok_or(Error::Mapping)?, path)
}

pub(crate) fn project_input(input: &crate::Input, path: &[Visit]) -> Result<Record, Error> {
    input
        .iter()
        .map(|(key, s)| {
            let value = match s {
                Source::Value(v) => v,
                Source::From(reference) => lookup(path, reference)?.1,
            };
            Ok((key.clone(), value.clone()))
        })
        .collect()
}

fn select<'a>(node: &'a Node, path: &[Visit]) -> Result<(&'a str, &'a Edge), Error> {
    match node {
        Node::Condition {
            source,
            equals,
            then,
            otherwise,
        } => Ok(if lookup(path, source)?.1 == equals {
            ("then", then)
        } else {
            ("otherwise", otherwise)
        }),
        Node::AiDecision { routes, .. } => {
            let review = path.last().ok_or(Error::Path)?;
            routes.select(&review.output)
        }
        Node::Switch {
            source,
            rules,
            default,
        } => {
            let value = lookup(path, source)?.1;
            Ok(rules
                .iter()
                .find(|r| r.test.matches(value))
                .map_or(("default", default), |r| (&r.id, &r.action)))
        }
        _ => Err(Error::Rule),
    }
}

impl Snapshot {
    /// Check raw gateway results and immutable run input before any rule
    /// runs. Never treat malformed data as a valid default or a low score.
    pub fn result(&self, id: &str, bytes: &[u8]) -> Result<Record, Error> {
        if bytes.len() > crate::MAX_BYTES
            || !matches!(
                self.graph().nodes.get(id),
                Some(
                    Node::Input { .. }
                        | Node::Model { .. }
                        | Node::Skill { .. }
                        | Node::Specialist { .. }
                        | Node::McpRead { .. }
                        | Node::McpWrite { .. }
                )
            )
        {
            return Err(Error::Result);
        }
        let value = json::decode(bytes).map_err(|_| Error::Result)?;
        let record = serde_json::from_value(value).map_err(|_| Error::Result)?;
        check(&self.shapes[id], &record)?;
        // Never commit an incoherent recommendation as a successful review.
        if let Some(Node::AiDecision { routes, .. }) = self.graph().nodes[id]
            .next()
            .and_then(|n| self.graph().nodes.get(n))
        {
            routes.select(&record)?;
        }
        Ok(record)
    }

    pub fn answer(&self, bytes: &[u8]) -> Result<Record, Error> {
        if bytes.len() > crate::MAX_BYTES {
            return Err(Error::Result);
        }
        let value = json::decode(bytes).map_err(|_| Error::Result)?;
        let record = serde_json::from_value(value).map_err(|_| Error::Result)?;
        check(&self.graph().output, &record)?;
        Ok(record)
    }

    pub fn path(&self, id: &str, path: &[Visit]) -> Result<&Node, Error> {
        let graph = self.graph();
        if path.len() >= graph.nodes.len() {
            return Err(Error::Path);
        }
        let mut expected = graph.entry.as_str();
        let mut seen = BTreeSet::new();
        for (i, v) in path.iter().enumerate() {
            if v.node != expected || v.id.is_nil() || !seen.insert(v.id) {
                return Err(Error::Path);
            }
            let node = &graph.nodes[expected];
            check(&self.shapes[expected], &v.output)?;
            if matches!(node, Node::Map { .. } | Node::HumanApproval { .. })
                && project(node, &path[..i])? != v.output
            {
                return Err(Error::Path);
            }
            expected = match node.next() {
                Some(next) => next,
                None => match select(node, &path[..i])?.1 {
                    Edge::Next(next) => next,
                    _ => return Err(Error::Path),
                },
            };
        }
        if expected != id {
            return Err(Error::Path);
        }
        Ok(&graph.nodes[id])
    }

    /// Materialize just the declared inputs of a model, read, mapping or
    /// final result. No node has implicit access to another node's fields.
    pub fn map(&self, id: &str, path: &[Visit]) -> Result<Record, Error> {
        let node = self.path(id, path)?;
        let record = project(node, path)?;
        if matches!(node, Node::Output { .. } | Node::HumanReview { .. }) {
            check(&self.graph().output, &record)?
        }
        Ok(record)
    }

    pub fn decide(
        &self,
        id: &str,
        path: &[Visit],
        counter: Counter,
    ) -> Result<Decision<'_>, Error> {
        let node = self.path(id, path)?;
        if let Some(name) = self.graph().region(id) {
            let region = &self.graph().loops[name];
            if !(1..=region.max_iterations).contains(&counter.iteration)
                || counter.stalled >= region.max_stalled
                || counter.stalled > counter.iteration.saturating_sub(2)
                || (region.score.is_none() && counter.stalled != 0)
                || counter.best.is_some_and(|s| !(0..=100).contains(&s))
                || (region.score.is_some() && counter.iteration > 1) != counter.best.is_some()
            {
                return Err(Error::Path);
            }
        } else if counter != Counter::default() {
            return Err(Error::Path);
        }
        // Human decisions reach this function only for an authenticated
        // return. Forward progress requires separate persisted approval.
        let (rule, edge) = match node {
            Node::HumanApproval { on_return, .. } => ("human_revision", on_return),
            _ => select(node, path)?,
        };
        let action = match edge {
            Edge::Next(next) => Action::Next(next),
            Edge::Outcome(_) if matches!(node, Node::AiDecision { .. }) => {
                Action::Review(Reason::Escalation)
            }
            Edge::Outcome(_) => Action::Review(Reason::DefaultHold),
            Edge::Reenter(name) => self.reenter(name, path, counter)?,
        };
        Ok(Decision { rule, action })
    }

    fn reenter<'a>(
        &'a self,
        name: &'a str,
        path: &[Visit],
        mut counter: Counter,
    ) -> Result<Action<'a>, Error> {
        let (region_id, region) = self
            .graph()
            .loops
            .iter()
            .find(|(_, r)| r.returns.contains_key(name))
            .ok_or(Error::Region)?;
        let edge = &region.returns[name];
        let keep = path
            .iter()
            .position(|v| v.node == edge.to)
            .ok_or(Error::Path)?;
        if counter.iteration >= region.max_iterations {
            return Ok(Action::Review(Reason::Iterations));
        }
        if let Some(score) = &region.score {
            let current = lookup(path, score)?.1.as_i64().ok_or(Error::Result)? as i32;
            if counter.best.is_none_or(|best| current > best) {
                counter.best = Some(current);
                counter.stalled = 0;
            } else {
                counter.stalled += 1;
                if counter.stalled >= region.max_stalled {
                    return Ok(Action::Review(Reason::NoImprovement));
                }
            }
        }
        counter.iteration += 1;
        let mut fields = BTreeMap::new();
        for (name, reference) in &edge.carry {
            let (source_visit, value) = lookup(path, reference)?;
            fields.insert(
                name.clone(),
                Carried {
                    source_visit,
                    value: value.clone(),
                },
            );
        }
        Ok(Action::Reenter(ReturnPlan {
            region: region_id,
            edge: name,
            to: &edge.to,
            keep,
            counter,
            context: &region.context,
            fields,
        }))
    }
}
