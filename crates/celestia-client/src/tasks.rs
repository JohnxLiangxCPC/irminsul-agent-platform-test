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
    answer: Option<String>,
    cost_pending: Option<bool>,
}

#[derive(Debug)]
pub struct Report {
    pub state: &'static str,
    pub version: i64,
    pub answer: Option<String>,
    pub cost_pending: Option<bool>,
    pub retry_after: Option<u32>,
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
        Ok(projection(&self.0.grant.access.scope, agent, &reply)?.task_id)
    }

    pub async fn query(&self, agent: &str, id: &str) -> Result<Report, Error> {
        self.observe(agent, id, None).await
    }

    /// Call once per committed cancellation. An uncertain response must
    /// be reconciled by query, never by resending the mutation.
    pub async fn cancel(&self, agent: &str, id: &str, key: &str) -> Result<Report, Error> {
        if !valid_key(key) {
            return Err(Error::InvalidArguments);
        }
        self.observe(agent, id, Some(key)).await
    }

    async fn observe(&self, agent: &str, id: &str, cancel: Option<&str>) -> Result<Report, Error> {
        if !identifier(agent) || !identifier(id) {
            return Err(Error::InvalidArguments);
        }
        let path = format!("/api/v1/tasks/{id}");
        let request = if let Some(key) = cancel {
            Request::post(format!("{path}/cancel"))
                .header("Idempotency-Key", key)
                .header(header::CONTENT_TYPE, "application/json")
                .body(b"{}".to_vec())
        } else {
            Request::get(path).body(Vec::new())
        }
        .map_err(|_| Error::Binding)?;
        let response = self
            .0
            .exchange(Gateway::Agent, request, StatusCode::OK)
            .await?;
        let mut p = projection(&self.0.grant.access.scope, agent, response.body())?;
        if p.task_id != id {
            return Err(Error::Binding);
        }
        let state = match p.state.as_str() {
            "submitted" => "pending",
            "working" => "working",
            "cancel_requested" => "cancel_requested",
            "completed" => "completed",
            "failed" => "failed",
            "canceled" => "canceled",
            _ => "unknown",
        };
        // The synthetic project returns status alone. The loopback Portal
        // fixture has an additional, separately authorized text contract.
        if cancel.is_some() || self.0.grant.access.revision != "agent-tasks-v1" {
            p.answer = None;
            p.cost_pending = None;
        }
        if p.answer
            .as_deref()
            .is_some_and(|s| state != "completed" || !valid_text(s))
        {
            return Err(Error::Malformed);
        }
        let retry_after = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|h| h.to_str().ok()?.parse::<u32>().ok())
            .filter(|n| *n > 0);
        Ok(Report {
            state,
            version: p.version.try_into().map_err(|_| Error::Malformed)?,
            answer: p.answer,
            cost_pending: p.cost_pending,
            retry_after,
        })
    }
}

fn projection(scope: &ProjectScope, agent: &str, bytes: &[u8]) -> Result<Projection, Error> {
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
    Ok(p)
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
        let parse = |body: &serde_json::Value| {
            projection(&scope, "test", body.to_string().as_bytes()).map(|p| p.task_id)
        };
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
