//! Fixed, in-process gateway route. No caller-supplied upstream addresses.
use super::{Fixture, Json, Router, StatusCode, get, post, submit};
use crate::{Operation, REVISION};
use axum::{
    Extension,
    body::{Body, to_bytes},
    extract::{Path, State},
    http::{HeaderMap, Request},
    response::{IntoResponse, Response},
};
use ring::hmac;
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};
use tower::ServiceExt;

#[derive(Clone)]
pub(super) struct SignedRoute {
    pub(super) runtime: Router,
    pub(super) release: Option<contracts::rollout::ReleasePin>,
    pub(super) version: String,
    pub(super) preview: bool,
    pub(super) key: hmac::Key,
}

impl Fixture {
    pub fn private_agent(&self, runtime: Router, version: String, key: [u8; 32]) -> Router {
        self.private_router(runtime, version, key, false)
    }

    pub fn preview_agent(&self, runtime: Router, version: String, key: [u8; 32]) -> Router {
        self.private_router(runtime, version, key, true)
    }

    fn private_router(
        &self,
        runtime: Router,
        version: String,
        key: [u8; 32],
        preview: bool,
    ) -> Router {
        let route = SignedRoute {
            release: None,
            preview,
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
            .route("/api/v1/tasks/by-key/{key}", get(lookup))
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

impl SignedRoute {
    async fn rpc(
        self,
        id: &str,
        owner: &str,
        method: &str,
        mut params: Value,
        expiry: Option<i64>,
    ) -> Result<Value, StatusCode> {
        let bad = StatusCode::BAD_GATEWAY;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| bad)?
            .as_secs();
        params["metadata"] = json!({"caller":"agent-gateway","audience":"agent-runtime",
            "tenant":"demo","project":"review","environment":"sandbox",
            "deployment":"review-private","versionId":self.version,
            "subject":owner,"platformTaskId":id,"expiresAt":expiry.unwrap_or(i64::MAX).min(now as i64+120)});
        if let Some(pin) = self.release {
            let meta = &mut params["metadata"];
            meta["environment"] = json!(contracts::pr::TARGET_ENV);
            meta["deployment"] = json!(pin.job_id);
            meta["release"] = json!(pin);
        }
        let body = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string();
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
        let bytes = to_bytes(response.into_body(), 32768)
            .await
            .map_err(|_| bad)?;
        let reply: Value = serde_json::from_slice(&bytes).map_err(|_| bad)?;
        if reply["jsonrpc"] != "2.0" || reply["id"] != id || reply.get("error").is_some() {
            return Err(bad);
        }
        Ok(reply["result"].clone())
    }

    pub(super) async fn forward(
        self,
        f: &Fixture,
        id: String,
        owner: String,
        input: String,
        expiry: Option<i64>,
    ) -> Result<(), StatusCode> {
        let bad = StatusCode::BAD_GATEWAY;
        let result=self.rpc(&id,&owner,"SendMessage",json!({
            "message":{"messageId":format!("message-{id}"),"role":"ROLE_USER","parts":[{"text":input}]}
        }),expiry).await?;
        let task = &result["task"];
        let upstream = task["id"].as_str().filter(|s| !s.is_empty()).ok_or(bad)?;
        if task["status"]["state"] != "TASK_STATE_SUBMITTED"
            || upstream == id
            || task["contextId"] != upstream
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

async fn task(
    State(f): State<Fixture>,
    Extension(route): Extension<SignedRoute>,
    Path(id): Path<String>,
    h: HeaderMap,
) -> Response {
    control(f, route, id, h, false).await
}

async fn cancel(
    State(f): State<Fixture>,
    Extension(route): Extension<SignedRoute>,
    Path(id): Path<String>,
    h: HeaderMap,
) -> Response {
    control(f, route, id, h, true).await
}

pub(super) async fn control(
    f: Fixture,
    route: SignedRoute,
    id: String,
    h: HeaderMap,
    cancel: bool,
) -> Response {
    let mut pending = None;
    let op = if cancel {
        Operation::CancelTask
    } else {
        Operation::GetTask
    };
    let response = f.respond(op, |world| {
        if world.no_delegation {
            return Err(StatusCode::FORBIDDEN);
        }
        let task = world.task(&h, &id, Some(&route))?;
        let upstream = task
            .runtime_id
            .clone()
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        pending = Some((
            task.owner.clone(),
            upstream,
            task.request.preview.as_ref().map(|p| p.expires_at),
        ));
        Ok(task.view())
    });
    let Some((owner, upstream, expiry)) = pending else {
        return response;
    };
    let method = if cancel { "CancelTask" } else { "GetTask" };
    let result = async {
        let task = route
            .clone()
            .rpc(&id, &owner, method, json!({"id":upstream}), expiry)
            .await?;
        let bad = StatusCode::BAD_GATEWAY;
        if task["id"] != upstream || task["contextId"] != upstream {
            return Err(bad);
        }
        let state = match task["status"]["state"].as_str() {
            Some("TASK_STATE_SUBMITTED") => "submitted",
            Some("TASK_STATE_WORKING") if task["metadata"]["cancelRequested"] == true => {
                "cancel_requested"
            }
            Some("TASK_STATE_WORKING") => "working",
            Some("TASK_STATE_COMPLETED") => "completed",
            Some("TASK_STATE_FAILED") => "failed",
            Some("TASK_STATE_CANCELED") => "cancelled",
            Some("TASK_STATE_UNSPECIFIED") if task["metadata"]["outcome"] == "unknown" => "unknown",
            _ => return Err(bad),
        };
        let mut world = f.0.lock().unwrap();
        if world.no_delegation {
            return Err(StatusCode::FORBIDDEN);
        }
        let record = world.task(&h, &id, Some(&route))?;
        if record.runtime_id.as_deref() != Some(&upstream) {
            return Err(bad);
        }
        let mut view = record.view();
        view["status"] = json!(state);
        if state == "completed" {
            let artifacts = task["artifacts"].as_array().ok_or(bad)?;
            let [artifact] = artifacts.as_slice() else {
                return Err(bad);
            };
            let [part] = artifact["parts"].as_array().ok_or(bad)?.as_slice() else {
                return Err(bad);
            };
            let text = part["text"]
                .as_str()
                .filter(|s| !s.trim().is_empty() && s.len() <= 4096)
                .ok_or(bad)?;
            if artifact["artifactId"] != "answer" {
                return Err(bad);
            }
            view["answer"] = json!(text);
        } else if task.get("artifacts").is_some() {
            return Err(bad);
        }
        if !matches!(state, "working" | "submitted") {
            record.dispatch_closed = true;
        }
        Ok(view)
    }
    .await;
    if !response.status().is_success() {
        return response;
    }
    let reply = match result {
        Ok(view) => Json(view).into_response(),
        Err(status) => status.into_response(),
    };
    (
        [
            ("x-fixture-revision", REVISION),
            ("cache-control", "no-store"),
        ],
        reply,
    )
        .into_response()
}

async fn lookup(
    State(f): State<Fixture>,
    Extension(route): Extension<SignedRoute>,
    Path(key): Path<String>,
    h: HeaderMap,
) -> Response {
    f.respond(Operation::GetTask, |world| {
        if world.no_delegation || !route.preview {
            return Err(StatusCode::FORBIDDEN);
        }
        let owner = crate::actor(&h)?;
        let id = world
            .tasks
            .iter()
            .find(|t| {
                t.owner == owner
                    && t.key == key
                    && t.runtime_id.is_some()
                    && t.route_version.as_deref() == Some(route.version.as_str())
                    && t.request.preview.is_some()
            })
            .ok_or(StatusCode::NOT_FOUND)?
            .id
            .clone();
        Ok(world.task(&h, &id, Some(&route))?.view())
    })
}
