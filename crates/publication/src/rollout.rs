//! Only authoritative status reads can qualify a rollout.
use contracts::rollout::{NODES, Registration, RegistrationState};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Register,
    Validate,
    Publish,
    Status,
    Smoke,
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Self::Register => "register",
            Self::Validate => "validate",
            Self::Publish => "publish",
            Self::Status => "status",
            Self::Smoke => "smoke",
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum Decision {
    Advance(Phase),
    Pending,
    Preview,
    Blocked,
}

/// A partial set of positive receipts is pending. Contradictory or unrelated
/// evidence cannot be repaired by adding positive receipts later.
pub fn assess(phase: Phase, result: &Registration) -> Decision {
    assess_for(phase, result, "private")
}

pub fn assess_for(phase: Phase, result: &Registration, visibility: &str) -> Decision {
    use Phase::*;
    use RegistrationState as Remote;

    if result.visibility != visibility || result.revision <= 0 {
        return Decision::Blocked;
    }
    match (phase, &result.status) {
        (Register, Remote::Registered) if result.nodes.is_empty() => Decision::Advance(Validate),
        (Validate, Remote::Validated) if result.nodes.is_empty() => Decision::Advance(Publish),
        (Publish | Status, Remote::Pending) => {
            let mut seen = HashSet::new();
            for ack in &result.nodes {
                if !NODES.contains(&ack.node.as_str())
                    || !seen.insert(&ack.node)
                    || !ack.accepted
                    || ack.revision != result.revision
                    || ack.digest != result.digest
                {
                    return Decision::Blocked;
                }
            }
            if phase == Publish {
                Decision::Advance(Status)
            } else if seen.len() == NODES.len() {
                Decision::Preview
            } else {
                Decision::Pending
            }
        }
        _ => Decision::Blocked,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn status_rejects_untrusted_or_conflicting_proof() {
        let a = json!({"node":"node-a","accepted":true,"revision":7,"digest":"d"});
        let b = json!({"node":"node-b","accepted":true,"revision":7,"digest":"d"});
        let status = json!({"id":"r","name":"test","digest":"d","status":"pending",
            "visibility":"private","operation":"job","revision":7,"nodes":[a,b]});
        let check = |s| assess(Phase::Status, &serde_json::from_value(s).unwrap());
        assert_eq!(check(status.clone()), Decision::Preview);
        for (field, value) in [
            ("node", json!("node-a")),
            ("node", json!("unknown")),
            ("digest", json!("other")),
            ("revision", json!(6)),
            ("accepted", json!(false)),
        ] {
            let mut changed = status.clone();
            changed["nodes"][1][field] = value;
            assert_eq!(check(changed), Decision::Blocked);
        }
        for (field, value) in [
            ("status", json!("validated")),
            ("visibility", json!("public")),
            ("revision", json!(8)),
        ] {
            let mut changed = status.clone();
            changed[field] = value;
            assert_eq!(check(changed), Decision::Blocked);
        }
        assert_eq!(
            assess(Phase::Publish, &serde_json::from_value(status).unwrap()),
            Decision::Advance(Phase::Status)
        );
    }
}
