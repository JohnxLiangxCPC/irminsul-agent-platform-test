//! A structured model review and a local decision are separate visits.
//! The model supplies a recommendation. Only the frozen graph supplies edges.
use crate::{AiRoutes, Edge, Error, Field, Fields, Graph, Node, Record};
use std::collections::{BTreeMap, BTreeSet};

type Links = BTreeMap<String, BTreeSet<String>>;

fn review_fields(fields: &Fields) -> bool {
    fields.len() == 4
        && matches!(fields.get("decision"),Some(Field::Choice{values})
            if values.len()==4 && ["approve","research","revise","escalate"].iter().all(|name| values.contains(*name)))
        && matches!(
            fields.get("score"),
            Some(Field::Integer { min: 0, max: 100 })
        )
        && ["reason", "feedback"]
            .iter()
            .all(|key| matches!(fields.get(*key), Some(Field::Text { max_bytes: 1..=512 })))
}

/// Called after DAG and loop validation, which checks every referenced
/// return, the score producer, its dominance and all carry mappings.
pub(super) fn validate(graph: &Graph, parents: &Links, dominates: &Links) -> Result<(), Error> {
    let mut gates = BTreeSet::new();
    for (id, node) in &graph.nodes {
        let Node::AiDecision { source, routes } = node else {
            continue;
        };
        let Some(reviewer) = source.strip_suffix(".score") else {
            return Err(Error::AiDecision);
        };
        if parents[id].len() != 1
            || !parents[id].contains(reviewer)
            || !matches!(graph.nodes.get(reviewer),Some(Node::Model{fields,..}) if review_fields(fields))
        {
            return Err(Error::AiDecision);
        }
        let AiRoutes {
            approve: Edge::Next(gate),
            revise: Edge::Reenter(revise),
            research: Edge::Reenter(research),
            escalate: Edge::Outcome(_),
        } = routes
        else {
            return Err(Error::AiDecision);
        };
        if !matches!(graph.nodes.get(gate), Some(Node::HumanReview { .. }))
            || parents[gate].len() != 1
        {
            return Err(Error::AiDecision);
        }
        gates.insert(gate);
        let region = graph
            .loops
            .values()
            .find(|r| r.members.contains(id))
            .ok_or(Error::Region)?;
        let target = |name: &str| region.returns.get(name).map(|e| &e.to).ok_or(Error::Region);
        let (writer, research) = (target(revise)?, target(research)?);
        if writer == research
            || writer == reviewer
            || !dominates[writer].contains(research)
            || ![writer, research]
                .iter()
                .all(|n| matches!(graph.nodes[*n], Node::Model { .. } | Node::Skill { .. }))
        {
            return Err(Error::AiDecision);
        }
    }
    // Until an authorized human response is supported, every exit from
    // an AI workflow must stop without returning an artifact.
    for (id, node) in &graph.nodes {
        if matches!(node, Node::HumanReview { .. }) && !gates.contains(id)
            || matches!(node, Node::Output { .. }) && !gates.is_empty()
        {
            return Err(Error::Gate);
        }
    }
    Ok(())
}

impl AiRoutes {
    /// Apply the same score bands at receipt and on checkpoint recovery.
    /// Only fixed labels may enter the audit record.
    pub(super) fn select(&self, review: &Record) -> Result<(&'static str, &Edge), Error> {
        let choice = review.get("decision").and_then(|v| v.as_str());
        let score = review.get("score").and_then(|v| v.as_i64());
        match (choice, score) {
            (Some("approve"), Some(90..=100)) => Ok(("approve", &self.approve)),
            (Some("revise"), Some(60..=89)) => Ok(("revise", &self.revise)),
            (Some("research"), Some(0..=59)) => Ok(("research", &self.research)),
            (Some("escalate"), Some(0..=100)) => Ok(("escalate", &self.escalate)),
            _ => Err(Error::Result),
        }
    }
}
