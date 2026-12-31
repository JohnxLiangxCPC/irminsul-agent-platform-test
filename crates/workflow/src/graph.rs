//! Validate the forward DAG separately from declared re-entry edges.
//! A binding must be available on every path, including after truncating
//! the active path for a return.
use crate::{Context, Edge, Error, Field, Fields, Graph, Node, Predicate, Source};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

type Names = BTreeSet<String>;
type Links = BTreeMap<String, Names>;
pub(crate) type Shapes = BTreeMap<String, Fields>;

struct Dag {
    order: Vec<String>,
    parents: Links,
    dominates: Links,
}

impl Dag {
    fn build(graph: &Graph, gates: &Names) -> Result<Self, Error> {
        if !matches!(graph.nodes.get(&graph.entry), Some(Node::Input { .. })) {
            return Err(Error::Graph);
        }
        let mut parents: Links = graph
            .nodes
            .keys()
            .map(|n| (n.clone(), Names::new()))
            .collect();
        for (id, node) in &graph.nodes {
            if matches!(node, Node::Input { .. }) && id != &graph.entry {
                return Err(Error::Graph);
            }
            let mut forward = false;
            for dest in node
                .next()
                .into_iter()
                .chain(node.edges().into_iter().filter_map(|edge| match edge {
                    Edge::Next(n) => Some(n.as_str()),
                    _ => None,
                }))
            {
                parents
                    .get_mut(dest)
                    .ok_or(Error::Graph)?
                    .insert(id.clone());
                forward = true;
            }
            if !forward && !matches!(node, Node::Output { .. } | Node::HumanReview { .. }) {
                return Err(Error::Graph);
            }
        }

        let mut order = vec![];
        let mut dominates = Links::new();
        while order.len() < parents.len() {
            let (id, prev) = parents
                .iter()
                .find(|(n, p)| {
                    !dominates.contains_key(*n) && p.iter().all(|a| dominates.contains_key(a))
                })
                .ok_or(Error::Graph)?;
            if prev.is_empty() && id != &graph.entry {
                return Err(Error::Graph);
            }
            // Intersection of predecessor sets gives precisely the nodes
            // guaranteed to have run when this step is reached.
            let mut paths = prev.iter().map(|p| &dominates[p]);
            let mut common = paths.next().cloned().unwrap_or_default();
            for other in paths {
                common.retain(|a| other.contains(a));
            }
            if matches!(
                graph.nodes[id],
                Node::Output { .. } | Node::HumanReview { .. }
            ) && (!graph.gates.is_subset(&common) || !gates.is_subset(&common))
            {
                return Err(Error::Gate);
            }
            common.insert(id.clone());
            dominates.insert(id.clone(), common);
            order.push(id.clone());
        }
        Ok(Self {
            order,
            parents,
            dominates,
        })
    }

    fn field<'a>(&self, types: &'a Shapes, id: &str, path: &str) -> Result<&'a Field, Error> {
        let (node, name) = path.split_once('.').ok_or(Error::Mapping)?;
        if id == node || !self.dominates[id].contains(node) {
            return Err(Error::Mapping);
        }
        types
            .get(node)
            .and_then(|f| f.get(name))
            .ok_or(Error::Mapping)
    }

    // Follow a chain of renames back to the actual producer. A constant
    // cannot make an exit reachable or stand in for a fresh evaluation.
    fn producer<'a>(graph: &'a Graph, mut path: &'a str) -> Result<&'a str, Error> {
        loop {
            let (node, key) = path.split_once('.').ok_or(Error::Mapping)?;
            match graph.nodes.get(node) {
                Some(Node::Map { input, .. }) => match input.get(key) {
                    Some(Source::From(reference)) => path = reference,
                    _ => return Err(Error::Rule),
                },
                Some(_) => return Ok(node),
                None => return Err(Error::Mapping),
            }
        }
    }

    fn shapes(&self, graph: &Graph) -> Result<Shapes, Error> {
        check_fields(&graph.output)?;
        let mut types = Shapes::new();
        for id in &self.order {
            let field = |path: &str| self.field(&types, id, path);
            let node = &graph.nodes[id];
            let shape = match node {
                Node::Parallel {
                    branches, merge, ..
                } => {
                    for branch in branches.values() {
                        for source in branch.input().values() {
                            if let Source::From(path) = source {
                                field(path)?;
                            }
                        }
                    }
                    merge.shape(branches)?
                }
                Node::SubWorkflow {
                    version, fields, ..
                } => {
                    if version.is_nil() {
                        return Err(Error::Child);
                    }
                    fields.clone()
                }
                Node::Input { fields, .. }
                | Node::Model { fields, .. }
                | Node::Skill { fields, .. } => fields.clone(),
                Node::McpRead { max_bytes, .. } => Fields::from([(
                    "text".into(),
                    Field::Text {
                        max_bytes: *max_bytes,
                    },
                )]),
                Node::Specialist { .. } => {
                    Fields::from([("report".into(), Field::Text { max_bytes: 2048 })])
                }
                Node::Wait { .. } => Fields::new(),
                Node::McpWrite { .. } => Fields::from([(
                    "status".into(),
                    Field::Choice {
                        values: Names::from(["recorded".into()]),
                    },
                )]),
                Node::Map { input, .. }
                | Node::HumanApproval { input, .. }
                | Node::HumanReview { input }
                | Node::Output { input } => {
                    let mut fields = Fields::new();
                    for (name, s) in input {
                        let ty = match s {
                            Source::From(path) => field(path)?.clone(),
                            Source::Value(value) => Field::literal(value)?,
                        };
                        fields.insert(name.clone(), ty);
                    }
                    if matches!(node, Node::Output { .. } | Node::HumanReview { .. })
                        && (fields.len() != graph.output.len()
                            || fields.iter().any(|(k, f)| {
                                !graph.output.get(k).is_some_and(|dest| f.fits(dest))
                            }))
                    {
                        return Err(Error::Mapping);
                    }
                    fields
                }
                Node::AiDecision { source, .. } => {
                    field(source)?;
                    Fields::new()
                }
                Node::Condition { source, equals, .. } => {
                    let ty = field(source)?;
                    Self::producer(graph, source)?;
                    if !ty.accepts(equals) || ty.cardinality() == Some(1) {
                        return Err(Error::Rule);
                    }
                    Fields::new()
                }
                Node::Switch {
                    source,
                    rules,
                    default,
                } => {
                    let ty = field(source)?;
                    Self::producer(graph, source)?;
                    let mut ids = BTreeSet::new();
                    let mut covered = 0_i64;
                    for (index, r) in rules.iter().enumerate() {
                        if r.id == "default"
                            || !ids.insert(&r.id)
                            || rules[..index]
                                .iter()
                                .any(|prev| prev.test.overlaps(&r.test))
                        {
                            return Err(Error::Rule);
                        }
                        covered += match &r.test {
                            Predicate::Equals(v) if ty.accepts(v) => 1,
                            Predicate::Range { min, max }
                                if min <= max
                                    && ty.accepts(&Value::from(*min))
                                    && ty.accepts(&Value::from(*max)) =>
                            {
                                i64::from(*max) - i64::from(*min) + 1
                            }
                            _ => return Err(Error::Rule),
                        }
                    }
                    // A dead default may be a fail-safe hold, never the only
                    // apparent path to a required exit.
                    if ty.cardinality() == Some(covered) && !matches!(default, Edge::Outcome(_)) {
                        return Err(Error::Rule);
                    }
                    Fields::new()
                }
            };
            if let Some(input) = node.input() {
                for source in input.values() {
                    if let Source::From(path) = source {
                        field(path)?;
                    }
                }
            }
            check_fields(&shape)?;
            types.insert(id.clone(), shape);
        }
        Ok(types)
    }

    fn regions(&self, graph: &Graph, types: &Shapes) -> Result<(), Error> {
        graph.check_nesting()?;
        let mut returns = BTreeMap::new();
        for (id, node) in &graph.nodes {
            for edge in node.edges() {
                if let Edge::Reenter(name) = edge
                    && returns.insert(name, id).is_some()
                {
                    return Err(Error::Region);
                }
            }
        }
        for (region_id, region) in &graph.loops {
            let inside = &region.members;
            if !inside.contains(&region.entry)
                || inside.contains(&region.exit)
                || inside.contains(&graph.entry)
                || !graph.nodes.contains_key(&region.exit)
            {
                return Err(Error::Region);
            }
            for id in inside {
                if matches!(
                    graph.nodes.get(id),
                    None | Some(
                        Node::Output { .. } | Node::HumanReview { .. } | Node::McpWrite { .. }
                    )
                ) {
                    return Err(Error::Region);
                }
            }
            let mut exits = false;
            for (to, prev) in &self.parents {
                for from in prev {
                    match (inside.contains(from), inside.contains(to)) {
                        (false, true) if to != &region.entry => return Err(Error::Region),
                        (true, false) if to != &region.exit => return Err(Error::Region),
                        (true, false) => exits = true,
                        _ => {}
                    }
                }
            }
            if !exits {
                return Err(Error::Region);
            }
            for (name, edge) in &region.returns {
                if returns.remove(name) != Some(&edge.from)
                    || edge.from == edge.to
                    || graph.region(&edge.from) != Some(region_id.as_str())
                    || graph.region(&edge.to) != Some(region_id.as_str())
                    || !inside.contains(&edge.from)
                    || !inside.contains(&edge.to)
                    || !self.dominates[&edge.from].contains(&edge.to)
                {
                    return Err(Error::Region);
                }
                let source = match &graph.nodes[&edge.from] {
                    Node::Condition { source, .. }
                    | Node::Switch { source, .. }
                    | Node::AiDecision { source, .. } => source,
                    Node::HumanApproval { .. }
                        if matches!(region.context, Context::Feedback)
                            && !edge.carry.contains_key("feedback") =>
                    {
                        region.score.as_ref().ok_or(Error::Region)?
                    }
                    _ => return Err(Error::Region),
                };
                let is_score = matches!(
                    self.field(types, &edge.from, source)?,
                    Field::Integer { min: 0, max: 100 }
                );
                if is_score && region.score.as_ref() != Some(source) {
                    return Err(Error::Region);
                }
                if let Some(score) = &region.score {
                    let producer = Self::producer(graph, score)?;
                    // A scored return must force a fresh review next time.
                    if !matches!(
                        self.field(types, &edge.from, score)?,
                        Field::Integer { min: 0, max: 100 }
                    ) || !self.dominates[producer].contains(&edge.to)
                    {
                        return Err(Error::Region);
                    }
                }
                let reset = matches!(region.context, Context::Reset);
                if reset != edge.carry.is_empty()
                    || (!reset
                        && !matches!(
                            graph.nodes[&edge.to],
                            Node::Model { .. } | Node::Skill { .. }
                        ))
                {
                    return Err(Error::Context);
                }
                for path in edge.carry.values() {
                    self.field(types, &edge.from, path)?;
                }
            }
        }
        if !returns.is_empty() {
            return Err(Error::Region);
        }
        Ok(())
    }
}

pub(crate) fn check_fields(fields: &Fields) -> Result<(), Error> {
    if fields
        .values()
        .any(|f| matches!(f,Field::Integer{min,max} if min>max))
    {
        return Err(Error::Mapping);
    }
    Ok(())
}

pub(crate) fn validate(graph: &Graph, policy: &crate::Policy) -> Result<Shapes, Error> {
    let dag = Dag::build(graph, &policy.gates.keys().cloned().collect())?;
    let types = dag.shapes(graph)?;
    dag.regions(graph, &types)?;
    crate::specialist::validate(graph, &dag.parents)?;
    crate::ai::validate(graph, &dag.parents, &dag.dominates)?;
    Ok(types)
}

impl Field {
    pub(crate) fn literal(value: &Value) -> Result<Self, Error> {
        match value {
            Value::Bool(_) => Ok(Self::Boolean),
            Value::String(s) => Ok(Self::Choice {
                values: Names::from([s.clone()]),
            }),
            _ => {
                let n = value
                    .as_i64()
                    .and_then(|v| v.try_into().ok())
                    .ok_or(Error::Mapping)?;
                Ok(Self::Integer { min: n, max: n })
            }
        }
    }
    pub(crate) fn accepts(&self, v: &Value) -> bool {
        match self {
            Self::Boolean => v.is_boolean(),
            Self::Choice { values } => v.as_str().is_some_and(|s| values.contains(s)),
            Self::Text { max_bytes } => v
                .as_str()
                .is_some_and(|s| !s.trim().is_empty() && s.len() <= *max_bytes),
            Self::Integer { min, max } => v
                .as_i64()
                .is_some_and(|n| (i64::from(*min)..=i64::from(*max)).contains(&n)),
        }
    }
    fn cardinality(&self) -> Option<i64> {
        match self {
            Self::Integer { min, max } => Some(i64::from(*max) - i64::from(*min) + 1),
            Self::Choice { values } => Some(values.len() as i64),
            Self::Boolean => Some(2),
            Self::Text { .. } => None,
        }
    }
    pub(crate) fn fits(&self, dest: &Self) -> bool {
        match (self, dest) {
            (Self::Boolean, Self::Boolean) => true,
            (Self::Integer { min, max }, Self::Integer { min: a, max: b }) => min >= a && max <= b,
            (Self::Text { max_bytes: a }, Self::Text { max_bytes: b }) => a <= b,
            (Self::Choice { values }, _) => values
                .iter()
                .all(|v| dest.accepts(&Value::from(v.as_str()))),
            _ => false,
        }
    }
}
impl Predicate {
    pub(crate) fn matches(&self, v: &Value) -> bool {
        match self {
            Self::Equals(a) => a == v,
            Self::Range { min, max } => v
                .as_i64()
                .is_some_and(|n| (i64::from(*min)..=i64::from(*max)).contains(&n)),
        }
    }
    fn overlaps(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Equals(v), p) | (p, Self::Equals(v)) => p.matches(v),
            (Self::Range { min, max }, Self::Range { min: a, max: b }) => a <= max && min <= b,
        }
    }
}
