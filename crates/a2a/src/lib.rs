//! Signed gateway-v1 binding. Authenticated submission, query and cancellation.
//! The signature covers the route, protocol version and exact JSON body.

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use contracts::{TaskStatus, rollout::ReleasePin};
use ring::hmac;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

#[cfg(test)]
mod delegation_tests;
mod projection;
pub use projection::workflow_reply;

pub use contracts::pr::{AGENT, DEPLOYMENT, PATH};
const PREFIX: &[u8] = b"POST /a2a/pr-summarizer\nA2A-Version: 1.0\n";

pub struct Submission {
    pub release: Option<ReleasePin>,
    pub platform_task_id: String,
    pub subject: String,
    pub operation_id: String,
    pub input: String,
    pub expires_at: i64,
    pub version_id: Uuid,
}

pub struct Lookup {
    pub release: Option<ReleasePin>,
    pub runtime_task_id: Uuid,
    pub platform_task_id: String,
    pub subject: String,
    pub version_id: Uuid,
    pub expires_at: i64,
    pub cancel: bool,
}

enum Call {
    Submit(Submission),
    Control(Lookup),
}

#[derive(Clone, Copy, Debug)]
pub enum Failure {
    NotFound,
    Unauthenticated,
    Forbidden,
    InvalidRequest,
    Conflict,
    StorageUnavailable,
}

pub trait Ingress: Send + Sync + 'static {
    fn accept(&self, message: Submission) -> impl Future<Output = Result<Uuid, Failure>> + Send;
    fn task(&self, request: Lookup) -> impl Future<Output = Result<TaskStatus, Failure>> + Send;
    /// The security sink receives codes only, including pre-authentication failures.
    fn report(&self, reason: Failure);
}

/// Trusted fixture gateway context, independent of message content.
/// The child receives no authority to delegate another task.
#[derive(Clone, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Parent {
    pub task_id: String,
    pub run_id: Uuid,
    pub version_id: Uuid,
    pub visit_id: Uuid,
    pub operation_id: Uuid,
    pub attempt_id: Uuid,
    pub depth: u8,
    pub tokens: i32,
    pub cost: i64,
}

struct Endpoint<I> {
    parent: Option<Parent>,
    release: Option<ReleasePin>,
    key: hmac::Key,
    version: Uuid,
    ingress: I,
    card: Option<Value>,
}

/// One pre-registered private workflow version. No public discovery route.
pub fn workflow_fixture<I: Ingress>(version: Uuid, key: [u8; 32], ingress: I) -> Router {
    workflow_endpoint(version, None, key, ingress)
}

pub fn published_workflow_fixture<I: Ingress>(
    pin: ReleasePin,
    key: [u8; 32],
    ingress: I,
) -> Router {
    workflow_endpoint(pin.version_id, Some(pin), key, ingress)
}

fn workflow_endpoint<I: Ingress>(
    version: Uuid,
    release: Option<ReleasePin>,
    key: [u8; 32],
    ingress: I,
) -> Router {
    Router::new()
        .route("/a2a/workflow", post(send::<I>))
        .layer(DefaultBodyLimit::max(96 * 1024))
        .with_state(Arc::new(Endpoint {
            parent: None,
            release,
            key: hmac::Key::new(hmac::HMAC_SHA256, &key),
            version,
            ingress,
            card: None,
        }))
}

pub const SPECIALIST_PATH: &str = "/a2a/pr-reviewer";
pub fn specialist_fixture<I: Ingress>(
    parent: Parent,
    release: Option<ReleasePin>,
    version: Uuid,
    key: [u8; 32],
    ingress: I,
) -> Router {
    Router::new()
        .route(SPECIALIST_PATH, post(send::<I>))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .with_state(Arc::new(Endpoint {
            parent: Some(parent),
            version,
            release,
            key: hmac::Key::new(hmac::HMAC_SHA256, &key),
            ingress,
            card: None,
        }))
}

pub fn fixture<I: Ingress>(addr: SocketAddr, version: Uuid, key: [u8; 32], ingress: I) -> Router {
    endpoint(
        contracts::pr::fixture_card(addr, version),
        version,
        None,
        key,
        ingress,
    )
}

pub fn container_fixture<I: Ingress>(version: Uuid, key: [u8; 32], ingress: I) -> Router {
    endpoint(
        contracts::pr::container_card(version),
        version,
        None,
        key,
        ingress,
    )
}

/// Only the trusted gateway harness provisions a verified target binding.
pub fn target_fixture<I: Ingress>(
    addr: SocketAddr,
    pin: ReleasePin,
    key: [u8; 32],
    ingress: I,
) -> Router {
    endpoint(
        contracts::pr::fixture_card(addr, pin.version_id),
        pin.version_id,
        Some(pin),
        key,
        ingress,
    )
}

fn endpoint<I: Ingress>(
    card: Value,
    version: Uuid,
    release: Option<ReleasePin>,
    key: [u8; 32],
    ingress: I,
) -> Router {
    let endpoint = Arc::new(Endpoint {
        parent: None,
        release,
        key: hmac::Key::new(hmac::HMAC_SHA256, &key),
        version,
        ingress,
        card: Some(card),
    });
    Router::new()
        .route("/.well-known/agent-card.json", get(card_handler::<I>))
        .route(PATH, post(send::<I>))
        .layer(DefaultBodyLimit::max(96 * 1024))
        .with_state(endpoint)
}

async fn card_handler<I: Ingress>(State(state): State<Arc<Endpoint<I>>>) -> impl IntoResponse {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(state.card.clone()),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rpc {
    jsonrpc: String,
    id: String,
    method: String,
    params: Params,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(untagged)]
enum Params {
    Submit {
        message: Message,
        metadata: Delegation,
    },
    Control {
        id: Uuid,
        metadata: Delegation,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Message {
    message_id: String,
    role: String,
    parts: [Part; 1],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Part {
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Delegation {
    #[serde(default, deserialize_with = "projection::present")]
    parent: Option<Parent>,
    caller: String,
    audience: String,
    tenant: String,
    project: String,
    environment: String,
    release: Option<ReleasePin>,
    deployment: String,
    version_id: Uuid,
    subject: String,
    platform_task_id: String,
    expires_at: i64,
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}

fn one<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut fields = h.get_all(name).iter();
    let value = fields.next()?.to_str().ok()?;
    fields.next().is_none().then_some(value)
}

impl<I: Ingress> Endpoint<I> {
    fn verify(&self, h: &HeaderMap, body: &[u8]) -> Result<(String, Call), Failure> {
        use Failure::*;
        let signature = one(h, "authorization")
            .and_then(|s| s.strip_prefix("Fixture-HMAC "))
            .filter(|s| s.len() == 64)
            .and_then(|s| hex::decode(s).ok())
            .ok_or(Unauthenticated)?;
        let (prefix, audience, deployment) = if self.parent.is_some() {
            (
                &b"POST /a2a/pr-reviewer\nA2A-Version: 1.0\n"[..],
                "pr-reviewer",
                "reviewer-private",
            )
        } else if self.card.is_none() {
            (
                &b"POST /a2a/workflow\nA2A-Version: 1.0\n"[..],
                "workflow-runtime",
                "workflow-private",
            )
        } else {
            (PREFIX, "agent-runtime", DEPLOYMENT)
        };
        hmac::verify(&self.key, &[prefix, body].concat(), &signature)
            .map_err(|_| Unauthenticated)?;
        if one(h, "a2a-version") != Some("1.0")
            || one(h, "content-type") != Some("application/json")
        {
            return Err(InvalidRequest);
        }
        let rpc: Rpc = serde_json::from_slice(body).map_err(|_| InvalidRequest)?;
        if rpc.jsonrpc != "2.0" || !identifier(&rpc.id) {
            return Err(InvalidRequest);
        }
        let grant = match &rpc.params {
            Params::Submit { metadata, .. } | Params::Control { metadata, .. } => metadata,
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Forbidden)?
            .as_secs() as i64;
        let bound = match &self.release {
            None => grant.environment == "sandbox" && grant.deployment == deployment,
            Some(pin) => {
                grant.environment == contracts::pr::TARGET_ENV
                    && grant.deployment == pin.job_id.to_string()
            }
        };
        let subject_allowed = if self.card.is_none()
            && let Some(pin) = &self.release
        {
            self.parent
                .as_ref()
                .is_none_or(|p| p.version_id == pin.version_id)
                && grant
                    .subject
                    .parse::<Uuid>()
                    .is_ok_and(|id| !id.is_nil() && id.to_string() == grant.subject)
        } else {
            grant.subject == "alice" || (self.card.is_none() && grant.subject == "author")
        };
        if grant.parent != self.parent
            || grant.parent.as_ref().is_some_and(|p| {
                p.depth != 1
                    || !identifier(&p.task_id)
                    || p.task_id == grant.platform_task_id
                    || p.tokens <= 0
                    || p.cost <= 0
                    || [
                        p.run_id,
                        p.version_id,
                        p.visit_id,
                        p.operation_id,
                        p.attempt_id,
                    ]
                    .iter()
                    .any(Uuid::is_nil)
            })
            || grant.caller != "agent-gateway"
            || grant.audience != audience
            || grant.tenant != "demo"
            || grant.project != "review"
            || !bound
            || grant.release != self.release
            || grant.version_id != self.version
            || !subject_allowed
            || !identifier(&grant.platform_task_id)
            || grant.expires_at <= now
            || grant.expires_at > now + 300
        {
            return Err(Forbidden);
        }
        let call = match (rpc.method.as_str(), rpc.params) {
            (
                "SendMessage",
                Params::Submit {
                    message,
                    metadata: grant,
                },
            ) => {
                let [part] = message.parts;
                if message.role != "ROLE_USER"
                    || !identifier(&message.message_id)
                    || part.text.trim().is_empty()
                    || part.text.len() > 65536
                    || part.text.contains('\0')
                {
                    return Err(InvalidRequest);
                }
                Call::Submit(Submission {
                    release: grant.release,
                    platform_task_id: grant.platform_task_id,
                    subject: grant.subject,
                    operation_id: message.message_id,
                    input: part.text,
                    expires_at: grant.expires_at,
                    version_id: self.version,
                })
            }
            (
                "GetTask" | "CancelTask",
                Params::Control {
                    id,
                    metadata: grant,
                },
            ) => Call::Control(Lookup {
                release: grant.release,
                runtime_task_id: id,
                platform_task_id: grant.platform_task_id,
                subject: grant.subject,
                version_id: self.version,
                expires_at: grant.expires_at,
                cancel: rpc.method == "CancelTask",
            }),
            _ => return Err(InvalidRequest),
        };
        Ok((rpc.id, call))
    }
}

fn project(id: Uuid, status: TaskStatus) -> Value {
    let state = match status {
        TaskStatus::Submitted => "TASK_STATE_SUBMITTED",
        TaskStatus::Working | TaskStatus::CancelRequested => "TASK_STATE_WORKING",
        TaskStatus::Completed(_) => "TASK_STATE_COMPLETED",
        TaskStatus::Failed | TaskStatus::ReviewRequired => "TASK_STATE_FAILED",
        TaskStatus::Cancelled => "TASK_STATE_CANCELED",
        TaskStatus::Unknown => "TASK_STATE_UNSPECIFIED",
    };
    let mut task = json!({"id":id,"contextId":id,"status":{"state":state}});
    match status {
        TaskStatus::Completed(answer) => {
            task["artifacts"] = json!([{"artifactId":"answer","parts":[{"text":answer}]}])
        }
        TaskStatus::CancelRequested => task["metadata"] = json!({"cancelRequested":true}),
        TaskStatus::Unknown => task["metadata"] = json!({"outcome":"unknown"}),
        TaskStatus::ReviewRequired => task["metadata"] = json!({"outcome":"review_required"}),
        _ => (),
    }
    task
}

async fn send<I: Ingress>(
    State(state): State<Arc<Endpoint<I>>>,
    headers: HeaderMap,
    body: Result<Bytes, axum::extract::rejection::BytesRejection>,
) -> Response {
    let body = match body {
        Ok(bytes) => bytes,
        Err(error) => {
            state.ingress.report(Failure::InvalidRequest);
            return error.status().into_response();
        }
    };
    let result = async {
        let (id, call) = state.verify(&headers, &body)?;
        let result = match call {
            Call::Submit(message) => {
                json!({"task":project(state.ingress.accept(message).await?,TaskStatus::Submitted)})
            }
            Call::Control(lookup) => {
                project(lookup.runtime_task_id, state.ingress.task(lookup).await?)
            }
        };
        Ok(json!({"jsonrpc":"2.0","id":id,"result":result}))
    }
    .await;
    let response = match result {
        Ok(value) => Json(value).into_response(),
        Err(failure) => {
            state.ingress.report(failure);
            match failure {
                Failure::Unauthenticated => StatusCode::UNAUTHORIZED,
                Failure::NotFound => StatusCode::NOT_FOUND,
                Failure::Forbidden => StatusCode::FORBIDDEN,
                Failure::InvalidRequest => StatusCode::BAD_REQUEST,
                Failure::Conflict => StatusCode::CONFLICT,
                Failure::StorageUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            }
            .into_response()
        }
    };
    ([(header::CACHE_CONTROL, "no-store")], response).into_response()
}
