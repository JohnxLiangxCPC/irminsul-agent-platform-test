//! Translate the single Portal fixture principal's task projection into
//! the existing signed Agent Gateway route. Never expose its internal RPC.
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use contracts::pr::{AGENT, PATH};
use http_body_util::{BodyExt, Limited};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use mock_gateway::Fixture;
use serde_json::{Value, json};
use std::{net::SocketAddr, time::Duration};
use tokio::{
    net::{TcpStream, lookup_host},
    time::timeout,
};
use tower::ServiceExt;

pub const REVISION: &str = "agent-tasks-v1";

pub fn routes(world: &Fixture) -> Result<Router, &'static str> {
    let version =
        std::fs::read_to_string("/run/secrets/version").map_err(|_| "missing fixture pin")?;
    let mut key = [0; 32];
    hex::decode_to_slice(
        std::fs::read_to_string("/run/secrets/ingress")
            .map_err(|_| "missing ingress key")?
            .trim(),
        &mut key,
    )
    .map_err(|_| "invalid ingress key")?;
    let rpc = Router::new().route(PATH, post(forward));
    Ok(Router::new()
        .route("/api/v1/tasks", post(project))
        .route("/api/v1/tasks/{id}", get(project))
        .route("/api/v1/tasks/{id}/cancel", post(project))
        .with_state(world.private_agent(rpc, version.trim().into(), key)))
}

// Only requests constructed by private_agent reach this function.
async fn forward(mut req: Request) -> Result<Response, StatusCode> {
    let bad = StatusCode::BAD_GATEWAY;
    timeout(Duration::from_secs(5), async move {
        let addr = lookup_host(("agent-runtime", 8320))
            .await
            .map_err(|_| bad)?
            .find(|addr| matches!(addr, SocketAddr::V4(v4) if v4.ip().is_private()))
            .ok_or(bad)?;
        let stream = TcpStream::connect(addr).await.map_err(|_| bad)?;
        let (mut sender, conn) = http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|_| bad)?;
        tokio::spawn(timeout(Duration::from_secs(5), conn));
        req.headers_mut()
            .insert(header::HOST, "agent-runtime:8320".parse().unwrap());
        let res = sender.send_request(req).await.map_err(|_| bad)?;
        let (parts, body) = res.into_parts();
        let bytes = Limited::new(body, 32768)
            .collect()
            .await
            .map_err(|_| bad)?
            .to_bytes();
        Ok(Response::from_parts(parts, Body::from(bytes)))
    })
    .await
    .map_err(|_| bad)?
}

async fn project(State(route): State<Router>, mut req: Request) -> Result<Response, StatusCode> {
    let bad = StatusCode::BAD_REQUEST;
    let get = req.method() == Method::GET;
    let submit = req.uri().path() == "/api/v1/tasks";
    if submit {
        let (mut parts, body) = req.into_parts();
        let bytes = to_bytes(body, 32768).await.map_err(|_| bad)?;
        let input: Value = serde_json::from_slice(&bytes).map_err(|_| bad)?;
        let key = parts
            .headers
            .get("idempotency-key")
            .and_then(|v| v.to_str().ok())
            .ok_or(bad)?;
        let text = input["input"]["parts"][0]["text"].as_str().ok_or(bad)?;
        if text.trim().is_empty()
            || text.len() > 4096
            || input
                != json!({"agent_id": AGENT,
            "input":{"messageId":key, "role":"ROLE_USER", "parts":[{"text":text}]}})
        {
            return Err(bad);
        }
        parts.headers.remove(header::CONTENT_LENGTH);
        req = Request::from_parts(
            parts,
            Body::from(json!({"agent":AGENT,"input":text}).to_string()),
        );
    }
    // The private router must extract its own path parameters exactly once.
    req.extensions_mut().clear();
    let res = route.oneshot(req).await.unwrap();
    if !res.status().is_success() {
        return Err(res.status());
    }
    let bad = StatusCode::BAD_GATEWAY;
    let raw = to_bytes(res.into_body(), 32768).await.map_err(|_| bad)?;
    let view: Value = serde_json::from_slice(&raw).map_err(|_| bad)?;
    let (version, state) = match view["status"].as_str().ok_or(bad)? {
        "submitted" => (1, "submitted"),
        "working" => (2, "working"),
        "cancel_requested" => (3, "cancel_requested"),
        "cancelled" => (4, "canceled"),
        s @ ("completed" | "failed" | "unknown") => (4, s),
        _ => return Err(bad),
    };
    let mut task = json!({"schema_version":1,"org_id":"demo","project_id":"review",
        "agent_id":AGENT,"task_id":view["id"],"version":version,"state":state});
    if get && state == "completed" {
        task["answer"] = view["answer"].clone();
    }
    let code = if submit {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    Ok((code, [(header::CACHE_CONTROL, "no-store")], Json(task)).into_response())
}
