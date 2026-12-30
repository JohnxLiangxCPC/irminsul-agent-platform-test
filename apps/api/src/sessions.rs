//! Private Studio fixture. Mount only behind a verified sandbox identity.
use crate::agents::{Caller, key, status};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{Next, from_fn, map_response},
    response::Response,
    routing::{delete, get, post},
};
use serde::Deserialize;
use sqlx::PgPool;
use storage::memory::controls::{Controls, Handle, Receipt};
use uuid::Uuid;

/// A server with the signed preview fixture configured injects this capability.
#[derive(Clone, Copy)]
pub struct SandboxSessions;

async fn require_sandbox(request: Request, next: Next) -> Result<Response, StatusCode> {
    if request.extensions().get::<SandboxSessions>().is_none() {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(next.run(request).await)
}

pub fn router(pool: PgPool) -> Router {
    Router::new()
        .route("/api/v1/sessions", post(start).get(list))
        .route("/api/v1/sessions/{id}/reset", post(invalidate::<false>))
        .route("/api/v1/sessions/{id}", delete(invalidate::<true>))
        .route("/api/v1/sessions/{id}/deletions/{receipt}", get(receipt))
        .layer(DefaultBodyLimit::max(1024))
        .layer(from_fn(require_sandbox))
        .layer(map_response(|mut response: Response| async move {
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            response
        }))
        .with_state(pool)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Start {
    version_id: Uuid,
    opt_in: bool,
}

async fn start(
    Caller(identity): Caller,
    State(pool): State<PgPool>,
    headers: HeaderMap,
    Json(body): Json<Start>,
) -> Result<(StatusCode, Json<Handle>), StatusCode> {
    if !body.opt_in {
        return Err(StatusCode::FORBIDDEN);
    }
    let key = key(&headers)?
        .parse()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let handle = Controls {
        pool: &pool,
        identity: &identity,
    }
    .start(key, body.version_id)
    .await
    .map_err(status)?;
    Ok((StatusCode::CREATED, Json(handle)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Generation {
    generation: i64,
}

async fn invalidate<const FORGET: bool>(
    Caller(identity): Caller,
    State(pool): State<PgPool>,
    Path(session_id): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<Generation>,
) -> Result<(StatusCode, Json<Receipt>), StatusCode> {
    let key = key(&headers)?
        .parse()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let result = Controls {
        pool: &pool,
        identity: &identity,
    }
    .invalidate(
        key,
        Handle {
            session_id,
            generation: body.generation,
        },
        FORGET,
    )
    .await
    .map_err(status)?;
    Ok((StatusCode::ACCEPTED, Json(result)))
}

async fn receipt(
    Caller(identity): Caller,
    State(pool): State<PgPool>,
    Path((id, receipt)): Path<(Uuid, Uuid)>,
) -> Result<Json<Receipt>, StatusCode> {
    Controls {
        pool: &pool,
        identity: &identity,
    }
    .status(id, receipt)
    .await
    .map(Json)
    .map_err(status)
}

async fn list(
    Caller(identity): Caller,
    State(pool): State<PgPool>,
) -> Result<Json<Vec<storage::memory::controls::Summary>>, StatusCode> {
    Controls {
        pool: &pool,
        identity: &identity,
    }
    .list()
    .await
    .map(Json)
    .map_err(status)
}
