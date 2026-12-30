//! Trusted fixture composition only. No browser-supplied deployment settings.
use crate::agents::{Caller, key, status};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode, header},
    middleware::map_response,
    response::Response,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::Value;
use sqlx::PgPool;
use std::{net::SocketAddr, sync::Arc};
use storage::{
    Identity,
    releases::{
        ReleaseStore,
        promotion::{Command, FixtureTarget},
    },
};
use uuid::Uuid;

struct Context {
    pool: PgPool,
    runtime: SocketAddr,
    target: FixtureTarget,
}

pub fn fixture(pool: PgPool, runtime: SocketAddr, target: FixtureTarget) -> Router {
    Router::new()
        .route("/api/v1/releases", get(list))
        .route("/api/v1/releases/{id}", get(read))
        .route("/api/v1/releases/{id}/rollback", post(rollback))
        .route("/api/v1/versions/{id}/release-review", get(review))
        .route("/api/v1/versions/{id}/releases", post(approve))
        .layer(DefaultBodyLimit::max(1024))
        .layer(map_response(|mut response: Response| async move {
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            response
        }))
        .with_state(Arc::new(Context {
            pool,
            runtime,
            target,
        }))
}

impl Context {
    async fn execute(
        &self,
        identity: &Identity,
        command: Command<'_>,
    ) -> Result<Json<Value>, StatusCode> {
        ReleaseStore {
            pool: &self.pool,
            identity,
            runtime: self.runtime,
        }
        .promotion(&self.target, command)
        .await
        .map(Json)
        .map_err(status)
    }
}

async fn list(
    Caller(who): Caller,
    State(s): State<Arc<Context>>,
) -> Result<Json<Value>, StatusCode> {
    s.execute(&who, Command::List).await
}
async fn read(
    Caller(who): Caller,
    State(s): State<Arc<Context>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, StatusCode> {
    s.execute(&who, Command::Status(id)).await
}
async fn review(
    Caller(who): Caller,
    State(s): State<Arc<Context>>,
    Path(version): Path<Uuid>,
) -> Result<Json<Value>, StatusCode> {
    s.execute(&who, Command::Review(version)).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Approval {
    review_digest: String,
    expires_at: i64,
}

async fn approve(
    Caller(who): Caller,
    State(s): State<Arc<Context>>,
    Path(version): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<Approval>,
) -> Result<(StatusCode, Json<Value>), StatusCode> {
    enqueue(&s, &who, version, None, &headers, body).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Rollback {
    version_id: Uuid,
    review_digest: String,
    expires_at: i64,
}

async fn rollback(
    Caller(who): Caller,
    State(s): State<Arc<Context>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<Rollback>,
) -> Result<(StatusCode, Json<Value>), StatusCode> {
    enqueue(
        &s,
        &who,
        body.version_id,
        Some(id),
        &headers,
        Approval {
            review_digest: body.review_digest,
            expires_at: body.expires_at,
        },
    )
    .await
}

async fn enqueue(
    s: &Context,
    who: &Identity,
    version: Uuid,
    rollback_of: Option<Uuid>,
    headers: &HeaderMap,
    body: Approval,
) -> Result<(StatusCode, Json<Value>), StatusCode> {
    let key = key(headers)?.parse().map_err(|_| StatusCode::BAD_REQUEST)?;
    let result = s
        .execute(
            who,
            Command::Approve {
                rollback_of,
                version,
                key,
                digest: &body.review_digest,
                expires_at: body.expires_at,
            },
        )
        .await?;
    Ok((StatusCode::ACCEPTED, result))
}
