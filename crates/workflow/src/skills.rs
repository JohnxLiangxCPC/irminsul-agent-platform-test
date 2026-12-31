//! Compile only the caller's exact selections. The registry supplies the
//! private identities and tools. Neither files nor registry IDs are draft input.
use super::*;
use definition::SkillSelector;
use std::collections::BTreeMap;

pub struct Draft(Document);

impl Draft {
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > MAX_BYTES {
            return Err(Error::Format);
        }
        Ok(Self(parse(json::decode(bytes)?)?))
    }
    pub fn selectors(&self) -> Result<Vec<&SkillSelector>, Error> {
        selectors(&self.0.spec)
    }
    pub fn compile(
        self,
        env: &Environment<'_>,
        releases: &[ResolvedSkill],
    ) -> Result<(Snapshot, Binding), Error> {
        compile_document(self.0, env, releases)
    }
}

fn selectors(graph: &Graph) -> Result<Vec<&SkillSelector>, Error> {
    let mut selected = BTreeMap::new();
    for node in graph.nodes.values() {
        if let Node::Skill { binding, .. } = node
            && (!binding.exact()
                || selected
                    .insert(&binding.name, binding)
                    .is_some_and(|p| p != binding)
                || selected.len() > 64)
        {
            return Err(Error::Skill);
        }
    }
    Ok(selected.into_values().collect())
}

pub(super) fn resolve(
    graph: &Graph,
    scope: &ProjectScope,
    releases: &[ResolvedSkill],
) -> Result<Vec<SkillPin>, Error> {
    let selected = selectors(graph)?;
    if selected.len() != releases.len() {
        return Err(Error::Skill);
    }
    let mut pins = Vec::<SkillPin>::new();
    for selector in selected {
        let release = releases
            .iter()
            .find(|r| r.pin.matches(selector))
            .ok_or(Error::Skill)?;
        if &release.scope != scope || pins.iter().any(|p| p.release_id == release.pin.release_id) {
            return Err(Error::Skill);
        }
        // Require an explicit typed input from every required MCP read at
        // each consuming node. Graph validation checks dominance on all paths.
        for node in graph.nodes.values() {
            if let Node::Skill { binding, input, .. } = node
                && binding == selector
            {
                for required in &release.required_tools {
                    if required.effect != "read"
                        || !input.values().any(|source| {
                            let Source::From(path) = source else {
                                return false;
                            };
                            path.strip_suffix(".text").is_some_and(|id| {
                                matches!(graph.nodes.get(id),Some(Node::McpRead{namespace,tool,..})
                                if namespace==&required.namespace && tool==&required.name)
                            })
                        })
                    {
                        return Err(Error::SkillTool);
                    }
                }
            }
        }
        pins.push(release.pin.clone());
    }
    Ok(pins)
}
