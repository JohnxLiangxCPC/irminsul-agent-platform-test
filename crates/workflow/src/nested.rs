//! Structured loop regions and verification of author-scoped child versions.
//! The caller resolves each requested UUID from its own private registry.
use super::*;
use contracts::Uuid;
use std::collections::BTreeMap;

impl Graph {
    pub fn region(&self, id: &str) -> Option<&str> {
        self.loops
            .iter()
            .filter(|(_, r)| r.members.contains(id))
            .min_by_key(|(_, r)| r.members.len())
            .map(|(name, _)| name.as_str())
    }

    pub fn nested(&self) -> bool {
        self.loops.values().any(|r| {
            self.loops.values().any(|outer| {
                r.members.len() < outer.members.len() && r.members.is_subset(&outer.members)
            })
        })
    }

    pub(crate) fn check_nesting(&self) -> Result<(), Error> {
        for (name, inner) in &self.loops {
            let mut enclosed = false;
            for (key, other) in &self.loops {
                if name == key || inner.members.is_disjoint(&other.members) {
                    continue;
                }
                if inner.members.len() > other.members.len() {
                    continue;
                }
                // Strict containment with an outer step on either side.
                // A third layer would have two enclosing regions.
                if enclosed
                    || inner.members == other.members
                    || !inner.members.is_subset(&other.members)
                    || inner.members.contains(&other.entry)
                    || !other.members.contains(&inner.exit)
                {
                    return Err(Error::Region);
                }
                enclosed = true;
            }
        }
        Ok(())
    }

    pub fn calls_workflow(&self) -> bool {
        self.nodes
            .values()
            .any(|n| matches!(n, Node::SubWorkflow { .. }))
    }

    fn composable(&self) -> bool {
        self.nodes.values().all(|n| {
            matches!(
                n,
                Node::Input { .. }
                    | Node::Output { .. }
                    | Node::Map { .. }
                    | Node::Model { .. }
                    | Node::McpRead { .. }
                    | Node::Parallel { .. }
                    | Node::Condition { .. }
                    | Node::Switch { .. }
                    | Node::SubWorkflow { .. }
            )
        })
    }
}

impl Snapshot {
    /// Returns None only once every reachable pin and interface has been
    /// verified. Bound the expanded tree as well as the number of lookups.
    pub fn next_child(&self, loaded: &BTreeMap<Uuid, Snapshot>) -> Result<Option<Uuid>, Error> {
        self.walk(loaded, 0, &mut 16)
    }

    fn walk(
        &self,
        loaded: &BTreeMap<Uuid, Snapshot>,
        depth: u8,
        left: &mut u8,
    ) -> Result<Option<Uuid>, Error> {
        let graph = self.graph();
        if (depth > 0 || graph.calls_workflow()) && !graph.composable() {
            return Err(Error::Child);
        }
        for node in graph.nodes.values() {
            let Node::SubWorkflow {
                version,
                digest,
                input,
                fields,
                ..
            } = node
            else {
                continue;
            };
            if depth >= 2 || *left == 0 {
                return Err(Error::Child);
            }
            *left -= 1;
            let Some(child) = loaded.get(version) else {
                return Ok(Some(*version));
            };
            if self.scope != child.scope
                || child.digest() != digest
                || json!(fields) != json!(child.graph().output)
            {
                return Err(Error::Child);
            }
            let required = child.fields(&child.graph().entry).ok_or(Error::Child)?;
            if !input.keys().eq(required.keys()) {
                return Err(Error::Child);
            }
            for (key, source) in input {
                let valid = match source {
                    Source::Value(v) => required[key].accepts(v),
                    Source::From(path) => {
                        let (id, field) = path.split_once('.').ok_or(Error::Child)?;
                        self.fields(id)
                            .and_then(|m| m.get(field))
                            .is_some_and(|ty| ty.fits(&required[key]))
                    }
                };
                if !valid {
                    return Err(Error::Child);
                }
            }
            if let Some(next) = child.walk(loaded, depth + 1, left)? {
                return Ok(Some(next));
            }
        }
        Ok(None)
    }
}
