//! Private selectors come from the draft. Only the scoped registry supplies
//! release identities, content digests and read requirements.
use crate::{CompileError, ProjectScope, Spec, Tool};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct SkillSelector {
    pub name: String,
    pub version: String,
}

#[derive(Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SkillPin {
    pub name: String,
    pub version: String,
    pub release_id: Uuid,
    pub digest: String,
}

pub struct ResolvedSkill {
    pub scope: ProjectScope,
    pub pin: SkillPin,
    pub required_tools: Vec<Tool>,
}

impl SkillSelector {
    pub fn exact(&self) -> bool {
        semver::Version::parse(&self.version).is_ok_and(|v| v.to_string() == self.version)
    }
}

impl SkillPin {
    pub fn matches(&self, selector: &SkillSelector) -> bool {
        self.name == selector.name
            && self.version == selector.version
            && !self.release_id.is_nil()
            && self.digest.strip_prefix("sha256:").is_some_and(|s| {
                s.len() == 64
                    && s.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
    }
}

impl Spec {
    pub(crate) fn valid_selectors(&self) -> bool {
        self.skill_bindings
            .windows(2)
            .all(|pair| pair[0].name < pair[1].name)
            && self.skill_bindings.iter().all(SkillSelector::exact)
    }

    pub(crate) fn matches_pins(&self, pins: &[SkillPin]) -> bool {
        self.skill_bindings.len() == pins.len()
            && self
                .skill_bindings
                .iter()
                .zip(pins)
                .enumerate()
                .all(|(i, (selector, pin))| {
                    pin.matches(selector)
                        && pins[..i].iter().all(|p| p.release_id != pin.release_id)
                })
    }

    /// Keep the draft's explicit tool list authoritative. The caller must
    /// still verify current tool grants and schemas at freeze time.
    pub fn check_skills(
        &self,
        scope: &ProjectScope,
        resolved: &[ResolvedSkill],
    ) -> Result<Vec<SkillPin>, CompileError> {
        if self.skill_bindings.len() != resolved.len() {
            return Err(CompileError::SkillUnavailable);
        }
        let mut pins = Vec::with_capacity(resolved.len());
        for selector in &self.skill_bindings {
            let release = resolved
                .iter()
                .find(|r| r.pin.name == selector.name)
                .ok_or(CompileError::SkillUnavailable)?;
            if &release.scope != scope {
                return Err(CompileError::InvalidScope);
            }
            if !release
                .required_tools
                .iter()
                .all(|t| t.effect == "read" && self.tools.contains(t))
            {
                return Err(CompileError::ToolUnavailable);
            }
            pins.push(release.pin.clone());
        }
        if !self.matches_pins(&pins) {
            return Err(CompileError::SkillUnavailable);
        }
        Ok(pins)
    }
}
