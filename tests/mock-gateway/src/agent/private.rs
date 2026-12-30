//! Fixed, in-process gateway route. No caller-supplied upstream addresses.
use super::{Fixture, Json, Router, StatusCode, cancel, get, post, submit, task};
use axum::{
    Extension,
    body::{Body, to_bytes},
    http::Request,
};
use ring::hmac;
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};
use tower::ServiceExt;

#[derive(Clone)]
pub(super) struct PrivateRoute {
    runtime: Router,
    version: String,
    key: hmac::Key,
}

impl Fixture {
    pub fn private_agent(&self, runtime: Router, version: String, key: [u8; 32]) -> Router {
        let route = PrivateRoute {
            runtime,
            version,
            key: hmac::Key::new(hmac::HMAC_SHA256, &key),
        };
        Router::new()
            .route(
                "/api/v1/agents",
                get(|| async { Json(json!({"agents":[]})) }),
            )
            .route("/api/v1/tasks", post(submit))
            .route("/api/v1/tasks/{id}", get(task))
            .route("/api/v1/tasks/{id}/cancel", post(cancel))
            .layer(Extension(route))
            .with_state(self.clone())
    }

    pub fn runtime_id(&self, platform_id: &str) -> Option<String> {
        self.0
            .lock()
            .unwrap()
            .tasks
            .iter()
            .find(|t| t.id == platform_id)?
            .runtime_id
            .clone()
    }
}

impl PrivateRoute {
    pub(super) async fn forward(
        self,
        f: &Fixture,
        id: String,
        owner: String,
        input: String,
    ) -> Result<(), StatusCode> {
        let bad = StatusCode::BAD_GATEWAY;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| bad)?
            .as_secs();
        let body = json!({
            "jsonrpc":"2.0","id":id,"method":"SendMessage","params":{
                "metadata":{"caller":"agent-gateway","audience":"agent-runtime",
                    "tenant":"demo","project":"review","environment":"sandbox",
                    "deployment":"review-private","versionId":self.version,
                    "subject":owner,"platformTaskId":id,"expiresAt":now+120},
                "message":{"messageId":format!("message-{id}"),"role":"ROLE_USER",
                           "parts":[{"text":input}]}
            }
        })
        .to_string();
        let signed = format!("POST /a2a/pr-summarizer\nA2A-Version: 1.0\n{body}");
        let signature = hex::encode(hmac::sign(&self.key, signed.as_bytes()).as_ref());
        let req = Request::post("/a2a/pr-summarizer")
            .header("authorization", format!("Fixture-HMAC {signature}"))
            .header("a2a-version", "1.0")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .map_err(|_| bad)?;
        let response = self.runtime.oneshot(req).await.unwrap();
        if response.status() != StatusCode::OK {
            return Err(response.status());
        }
        let bytes = to_bytes(response.into_body(), 8192)
            .await
            .map_err(|_| bad)?;
        let reply: Value = serde_json::from_slice(&bytes).map_err(|_| bad)?;
        let task = &reply["result"]["task"];
        let upstream = task["id"].as_str().filter(|s| !s.is_empty()).ok_or(bad)?;
        if reply["jsonrpc"] != "2.0"
            || reply["id"] != id
            || reply.get("error").is_some()
            || task["status"]["state"] != "TASK_STATE_SUBMITTED"
            || upstream == id
        {
            return Err(bad);
        }
        let mut world = f.0.lock().unwrap();
        let record = world.tasks.iter_mut().find(|t| t.id == id).ok_or(bad)?;
        if record
            .runtime_id
            .as_deref()
            .is_some_and(|old| old != upstream)
        {
            return Err(bad);
        }
        record.runtime_id = Some(upstream.into());
        Ok(())
    }
}
