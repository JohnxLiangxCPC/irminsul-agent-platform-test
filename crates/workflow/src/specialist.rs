//! The first delegate is a read-only PR reviewer. Only the high branch of
//! the fixed classification can reach it. Neither a model nor an author can
//! choose a destination or forward arbitrary input or working context.
use crate::{Edge, Error, Field, Graph, Input, Node, Source};
use std::collections::{BTreeMap, BTreeSet};

fn mapped(input: &Input, key: &str, node: &str, field: &str) -> bool {
    matches!(input.get(key),Some(Source::From(path)) if path==&format!("{node}.{field}"))
}

pub(super) fn validate(
    g: &Graph,
    parents: &BTreeMap<String, BTreeSet<String>>,
) -> Result<(), Error> {
    let mut delegates = g
        .nodes
        .iter()
        .filter(|(_, n)| matches!(n, Node::Specialist { .. }));
    let Some((id, Node::Specialist { input, next, .. })) = delegates.next() else {
        return Ok(());
    };
    if delegates.next().is_some()
        || !g.loops.is_empty()
        || g.nodes.values().any(|n| matches!(n, Node::McpWrite { .. }))
    {
        return Err(Error::Specialist);
    }
    let parent = |key: &str| -> Result<&String, Error> {
        let sources = &parents[key];
        sources
            .first()
            .filter(|_| sources.len() == 1)
            .ok_or(Error::Specialist)
    };
    let check = parent(id)?;
    let model = parent(check)?;
    let read = parent(model)?;
    let Node::Condition {
        source,
        equals,
        then: Edge::Next(high),
        otherwise: Edge::Next(low),
    } = &g.nodes[check]
    else {
        return Err(Error::Specialist);
    };
    let Node::Model {
        input: classify,
        fields,
        alias,
        ..
    } = &g.nodes[model]
    else {
        return Err(Error::Specialist);
    };
    let Node::McpRead {
        input: args,
        tool,
        namespace,
        ..
    } = &g.nodes[read]
    else {
        return Err(Error::Specialist);
    };
    let Node::Input { fields: entry, .. } = &g.nodes[&g.entry] else {
        return Err(Error::Specialist);
    };
    let Node::Output { input: answer } = &g.nodes[next] else {
        return Err(Error::Specialist);
    };
    // Neither result may claim another branch's work or include unrelated fields.
    let Node::Map {
        input: direct,
        next: done,
    } = &g.nodes[low]
    else {
        return Err(Error::Specialist);
    };
    let Node::Output { input: plain } = &g.nodes[done] else {
        return Err(Error::Specialist);
    };
    if answer.len() != 2
        || plain.len() != 2
        || classify.len() != 2
        || args.len() != 1
        || !mapped(direct, "message", model, "report")
        || !mapped(plain, "report", low, "message")
        || !matches!(plain.get("status"),Some(Source::Value(s)) if s=="reviewed")
    {
        return Err(Error::Specialist);
    }
    if parent(read)? != &g.entry
        || parent(next)? != id
        || high != id
        || low == id
        || source != &format!("{model}.level")
        || equals != "high"
        || !matches!(fields.get("level"),Some(Field::Choice{values}) if values.len()==2 && values.contains("low") && values.contains("high"))
        || !matches!(
            fields.get("report"),
            Some(Field::Text {
                max_bytes: 1..=2048
            })
        )
        || !matches!(
            entry.get("number"),
            Some(Field::Integer {
                min: 1..,
                max: ..=1_000_000
            })
        )
        || !matches!(entry.get("repository"),Some(Field::Choice{values}) if values.len()==1 && values.contains("demo/review"))
        || namespace != "engineering"
        || tool != "github__read_pr"
        || alias != "review-fast"
        || !mapped(args, "number", &g.entry, "number")
        || !mapped(classify, "diff", read, "text")
        || !mapped(classify, "repository", &g.entry, "repository")
        || input.len() != 2
        || !mapped(input, "report", model, "report")
        || !mapped(input, "number", &g.entry, "number")
        || !mapped(answer, "report", id, "report")
        || !matches!(answer.get("status"),Some(Source::Value(s)) if s=="specialist reviewed")
    {
        return Err(Error::Specialist);
    }
    Ok(())
}
