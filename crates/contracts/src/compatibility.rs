//! Inference prerequisites for one environment and contract revision.
//! Passing these checks alone never authorizes a run or a release.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Untested,
    FixturePass,
    LivePass,
    Blocked,
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Environment {
    Fixture,
    Live,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Workload {
    TextOnly,
    ToolAgent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blocker {
    DelegatedAccess(Status),
    TextInference(Status),
    ToolCalling(Status),
}

/// Populate only from current evidence for the same target and binding.
/// Discovery alone leaves tool calling untested.
#[derive(Default)]
pub struct InferenceEvidence {
    pub delegated_access: Status,
    pub text_inference: Status,
    pub tool_calling: Status,
}

impl InferenceEvidence {
    /// Check the requested workload without silently downgrading a tool agent.
    pub fn check(&self, target: Environment, workload: Workload) -> Result<(), Blocker> {
        let required = match target {
            Environment::Fixture => Status::FixturePass,
            Environment::Live => Status::LivePass,
        };
        if self.delegated_access != required {
            return Err(Blocker::DelegatedAccess(self.delegated_access));
        }
        match workload {
            Workload::ToolAgent if self.tool_calling != required => {
                Err(Blocker::ToolCalling(self.tool_calling))
            }
            Workload::TextOnly if self.text_inference != required => {
                Err(Blocker::TextInference(self.text_inference))
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_success_cannot_enable_live_operations() {
        let mut evidence = InferenceEvidence {
            delegated_access: Status::FixturePass,
            tool_calling: Status::FixturePass,
            text_inference: Status::FixturePass,
        };
        for workload in [Workload::TextOnly, Workload::ToolAgent] {
            assert_eq!(evidence.check(Environment::Fixture, workload), Ok(()));
            assert_eq!(
                evidence.check(Environment::Live, workload),
                Err(Blocker::DelegatedAccess(Status::FixturePass))
            );
        }
        evidence.delegated_access = Status::LivePass;
        assert_eq!(
            evidence.check(Environment::Live, Workload::ToolAgent),
            Err(Blocker::ToolCalling(Status::FixturePass))
        );
        assert_eq!(
            evidence.check(Environment::Live, Workload::TextOnly),
            Err(Blocker::TextInference(Status::FixturePass))
        );
    }

    #[test]
    fn missing_evidence_fails_closed() {
        let mut evidence = InferenceEvidence::default();
        assert_eq!(
            evidence.check(Environment::Live, Workload::ToolAgent),
            Err(Blocker::DelegatedAccess(Status::Untested))
        );
        evidence.delegated_access = Status::LivePass;
        assert_eq!(
            evidence.check(Environment::Live, Workload::ToolAgent),
            Err(Blocker::ToolCalling(Status::Untested))
        );
        evidence.tool_calling = Status::LivePass;
        assert_eq!(
            evidence.check(Environment::Live, Workload::ToolAgent),
            Ok(())
        );
    }
}
