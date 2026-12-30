//! Plain-text Agent Gateway tasks. A platform ID is private to the service.
use crate::{Audience, Error, Gateway, Grant, Transport, catalog::identifier, session::Session};
use contracts::catalog::ProjectScope;
use http::{Request, StatusCode, header};
use serde::Deserialize;
use serde_json::json;

pub const MAX_TEXT_BYTES: usize = 4096;

pub struct TaskClient<T>(Session<T>);

#[derive(Deserialize)]
struct Projection {
    schema_version: u8,
    org_id: String,
    project_id: String,
    agent_id: String,
    task_id: String,
    upstream_id: Option<String>,
    version: u64,
    state: String,
}

pub fn valid_text(text: &str) -> bool {
    text.len() <= MAX_TEXT_BYTES && !text.trim().is_empty() && !text.contains('\0')
}

pub fn valid_key(key: &str) -> bool {
    (1..=128).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

impl<T: Transport> TaskClient<T> {
    pub fn new(grant: Grant, transport: T) -> Result<Self, Error> {
        Ok(Self(Session::new(grant, Audience::User, transport)?))
    }

    /// Call only after committing the owner-scoped intent. Reuse both the
    /// header and message ID when explicitly reconciling an uncertain send.
    pub async fn submit(&self, agent: &str, input: &str, key: &str) -> Result<String, Error> {
        if !identifier(agent) || !valid_text(input) || !valid_key(key) {
            return Err(Error::InvalidArguments);
        }
        let body = json!({"agent_id": agent, "input": {
            "messageId":key, "role":"ROLE_USER", "parts":[{"text":input}]
        }});
        let request = Request::post("/api/v1/tasks")
            .header(header::CONTENT_TYPE, "application/json")
            .header("Idempotency-Key", key)
            .body(body.to_string().into_bytes())
            .map_err(|_| Error::Binding)?;
        let reply = self
            .0
            .send_expected(Gateway::Agent, request, StatusCode::ACCEPTED)
            .await?;
        platform_id(&self.0.grant.access.scope, agent, &reply)
    }
}

fn platform_id(scope: &ProjectScope, agent: &str, bytes: &[u8]) -> Result<String, Error> {
    let p: Projection = serde_json::from_slice(bytes).map_err(|_| Error::Malformed)?;
    if p.schema_version != 1
        || p.org_id != scope.tenant
        || p.project_id != scope.project
        || p.agent_id != agent
        || !identifier(&p.task_id)
        || p.upstream_id.as_ref() == Some(&p.task_id)
        || p.version == 0
        || !matches!(
            p.state.as_str(),
            "submitted"
                | "working"
                | "cancel_requested"
                | "completed"
                | "failed"
                | "canceled"
                | "unknown"
                | "input_required"
                | "approval_required"
        )
    {
        return Err(Error::Binding);
    }
    Ok(p.task_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_checks_scope_agent_and_platform_identity() {
        let scope = ProjectScope {
            tenant: "north".into(),
            project: "review".into(),
        };
        let reply = json!({"schema_version":1,"org_id":"north","project_id":"review","agent_id":"test",
            "task_id":"platform","upstream_id":"external","version":1,"state":"working"});
        let parse =
            |body: &serde_json::Value| platform_id(&scope, "test", body.to_string().as_bytes());
        assert_eq!(parse(&reply).unwrap(), "platform");
        for (name, value) in [
            ("schema_version", json!(2)),
            ("org_id", json!("another")),
            ("project_id", json!("other")),
            ("agent_id", json!("copy")),
            ("task_id", json!("../unsafe")),
            ("task_id", json!("external")),
            ("state", json!("unverified")),
            ("version", json!(0)),
        ] {
            let mut bad = reply.clone();
            bad[name] = value;
            assert_eq!(parse(&bad), Err(Error::Binding));
        }
        assert!(!valid_key("X\r\n"));
        assert!(!valid_text(" \n"));
        assert!(!valid_text(&"字".repeat(1366)));
        assert!(valid_text(&"字".repeat(1365)));
    }
}
