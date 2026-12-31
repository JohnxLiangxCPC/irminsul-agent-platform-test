//! A structured model review and a local decision are separate visits.
//! The model supplies a recommendation. Only the frozen graph supplies edges.
use crate::{AiRoutes, Edge, Error, Field, Fields, Graph, Node, Record, Source};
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
        if !matches!(
            graph.nodes.get(gate),
            Some(Node::HumanReview { .. } | Node::HumanApproval { .. })
        ) || parents[gate].len() != 1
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
        if let Node::HumanApproval {
            input,
            on_return: Edge::Reenter(edge),
            ..
        } = &graph.nodes[gate]
        {
            let draft = format!("{writer}.draft");
            if !matches!(&graph.nodes[writer],Node::Model{fields,..}|Node::Skill{fields,..}
                if matches!(fields.get("draft"),Some(Field::Text{max_bytes:1..=4096})))
                || target(edge)? != writer
                || input.len() != 1
                || !matches!(input.get("draft"),Some(Source::From(path)) if path == &draft)
                || !matches!(graph.nodes[reviewer].input().and_then(|i|i.get("draft")),Some(Source::From(path)) if path == &draft)
            {
                return Err(Error::Gate);
            }
        }
    }
    // The single fixture effect consumes only the exact reviewed projection.
    // Its sole successor returns the confirmed outcome.
    let mut result = None;
    for (id, node) in &graph.nodes {
        match node {
            Node::HumanReview { .. } if !gates.contains(id) => return Err(Error::Gate),
            Node::HumanApproval { next, .. }
                if !gates.contains(id) || !matches!(graph.nodes[next], Node::McpWrite { .. }) =>
            {
                return Err(Error::Gate);
            }
            Node::McpWrite { input, next, .. } => {
                let gate = parents[id].first().ok_or(Error::Gate)?;
                let Some(Node::Output { input: output }) = graph.nodes.get(next) else {
                    return Err(Error::Gate);
                };
                if result.replace(next).is_some()
                    || parents[id].len() != 1
                    || parents[next].len() != 1
                    || !matches!(graph.nodes[gate], Node::HumanApproval { .. })
                    || input.len() != 1
                    || !matches!(input.get("draft"),Some(Source::From(path)) if path==&format!("{gate}.draft"))
                    || output.len() != 1
                    || !matches!(output.get("status"),Some(Source::From(path)) if path==&format!("{id}.status"))
                {
                    return Err(Error::Gate);
                }
            }
            _ => {}
        }
    }
    if !gates.is_empty()
        && graph
            .nodes
            .iter()
            .any(|(id, n)| matches!(n, Node::Output { .. }) && Some(id) != result)
    {
        return Err(Error::Gate);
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
