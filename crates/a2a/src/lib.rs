//! Private gateway-v1 binding. Only authenticated SendMessage is enabled.
//! The signature covers the route, protocol version and exact JSON body.

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use ring::hmac;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub const PATH: &str = "/a2a/pr-summarizer";
const PREFIX: &[u8] = b"POST /a2a/pr-summarizer\nA2A-Version: 1.0\n";
pub const AGENT: &str = "pr-summarizer";
pub const DEPLOYMENT: &str = "review-private";

pub struct Submission {
    pub platform_task_id: String,
    pub subject: String,
    pub operation_id: String,
    pub input: String,
    pub expires_at: i64,
    pub version_id: Uuid,
}

#[derive(Clone, Copy, Debug)]
pub enum Failure {
    Unauthenticated,
    Forbidden,
    InvalidRequest,
    Conflict,
    StorageUnavailable,
}

pub trait Ingress: Send + Sync + 'static {
    fn accept(&self, message: Submission) -> impl Future<Output = Result<Uuid, Failure>> + Send;
    /// The security sink receives codes only, including pre-authentication failures.
    fn report(&self, reason: Failure);
}

struct Endpoint<I> {
    key: hmac::Key,
    version: Uuid,
    ingress: I,
    card: Value,
}

pub fn fixture<I: Ingress>(addr: SocketAddr, version: Uuid, key: [u8; 32], ingress: I) -> Router {
    assert!(addr.ip().is_loopback() && addr.port() != 0);
    let card = json!({
        "name":AGENT,"description":"Summarize a pull request.","version":version,
        "supportedInterfaces":[{"url":format!("http://{addr}{PATH}"),
            "protocolBinding":"JSONRPC","protocolVersion":"1.0"}],
        "capabilities":{},"defaultInputModes":["text/plain"],"defaultOutputModes":["text/plain"],
        "skills":[{"id":"summarize-pull-request","name":"Summarize a pull request",
            "description":"Summarize a pull request using read-only access.","tags":["review"]}]
    });
    let endpoint = Arc::new(Endpoint {
        key: hmac::Key::new(hmac::HMAC_SHA256, &key),
        version,
        ingress,
        card,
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
struct Params {
    message: Message,
    metadata: Delegation,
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
    caller: String,
    audience: String,
    tenant: String,
    project: String,
    environment: String,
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
    fn verify(&self, h: &HeaderMap, body: &[u8]) -> Result<(String, Submission), Failure> {
        use Failure::*;
        let signature = one(h, "authorization")
            .and_then(|s| s.strip_prefix("Fixture-HMAC "))
            .filter(|s| s.len() == 64)
            .and_then(|s| hex::decode(s).ok())
            .ok_or(Unauthenticated)?;
        hmac::verify(&self.key, &[PREFIX, body].concat(), &signature)
            .map_err(|_| Unauthenticated)?;
        if one(h, "a2a-version") != Some("1.0")
            || one(h, "content-type") != Some("application/json")
        {
            return Err(InvalidRequest);
        }
        let rpc: Rpc = serde_json::from_slice(body).map_err(|_| InvalidRequest)?;
        let message = rpc.params.message;
        let [part] = message.parts;
        if rpc.jsonrpc != "2.0"
            || rpc.method != "SendMessage"
            || !identifier(&rpc.id)
            || message.role != "ROLE_USER"
            || !identifier(&message.message_id)
            || part.text.trim().is_empty()
            || part.text.len() > 65536
            || part.text.contains('\0')
        {
            return Err(InvalidRequest);
        }
        let grant = rpc.params.metadata;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Forbidden)?
            .as_secs() as i64;
        if grant.caller != "agent-gateway"
            || grant.audience != "agent-runtime"
            || grant.tenant != "demo"
            || grant.project != "review"
            || grant.environment != "sandbox"
            || grant.deployment != DEPLOYMENT
            || grant.version_id != self.version
            || grant.subject != "alice"
            || !identifier(&grant.platform_task_id)
            || grant.expires_at <= now
            || grant.expires_at > now + 300
        {
            return Err(Forbidden);
        }
        Ok((
            rpc.id,
            Submission {
                platform_task_id: grant.platform_task_id,
                subject: grant.subject,
                operation_id: message.message_id,
                input: part.text,
                expires_at: grant.expires_at,
                version_id: self.version,
            },
        ))
    }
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
        let (id, message) = state.verify(&headers, &body)?;
        let task = state.ingress.accept(message).await?;
        Ok(json!({"jsonrpc":"2.0","id":id,"result":{"task":{
            "id":task, "contextId":task,"status":{"state":"TASK_STATE_SUBMITTED"}
        }}}))
    }
    .await;
    let response = match result {
        Ok(value) => Json(value).into_response(),
        Err(failure) => {
            state.ingress.report(failure);
            match failure {
                Failure::Unauthenticated => StatusCode::UNAUTHORIZED,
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
