//! Releases may originate only from an independent decision on a pinned submission.
use super::{Caller, cursor, request_key, status, store};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use serde::Deserialize;
use sqlx::PgPool;
use storage::skill_drafts::{
    registry::{Release, ReleaseDetail},
    review::{Receipt, Review, Submission},
};
use uuid::Uuid;

pub(super) fn routes() -> Router<PgPool> {
    Router::new()
        .route(
            "/api/v1/skills/{name}/submissions",
            get(history).post(submit),
        )
        .route("/api/v1/skill-submissions", get(queue))
        .route("/api/v1/skill-submissions/{id}", get(detail))
        .route("/api/v1/skill-submissions/{id}/decisions", post(decide))
        .route(
            "/api/v1/skills/{name}/versions",
            get(versions).post(refuse).put(refuse),
        )
        .route(
            "/api/v1/skills/{name}/versions/{version}",
            get(version).post(refuse).put(refuse).patch(refuse),
        )
}

async fn submit(
    caller: Caller,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
    headers: HeaderMap,
    input: Bytes,
) -> Result<(StatusCode, Json<Receipt>), StatusCode> {
    let saved = store(&pool, &caller)
        .submit(&name, request_key(&headers)?, &input)
        .await
        .map_err(status)?;
    Ok((StatusCode::CREATED, Json(saved)))
}

async fn decide(
    caller: Caller,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    input: Bytes,
) -> Result<Json<Receipt>, StatusCode> {
    store(&pool, &caller)
        .decide(id, request_key(&headers)?, &input)
        .await
        .map(Json)
        .map_err(status)
}

async fn refuse(caller: Caller, State(pool): State<PgPool>) -> StatusCode {
    match store(&pool, &caller).record_direct_release_denial().await {
        Err(error) => status(error),
        Ok(()) => StatusCode::FORBIDDEN,
    }
}

async fn history(
    caller: Caller,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
    RawQuery(query): RawQuery,
) -> Result<Json<Vec<Submission>>, StatusCode> {
    store(&pool, &caller)
        .submissions(Some(&name), cursor(query)?)
        .await
        .map(Json)
        .map_err(status)
}

async fn queue(
    caller: Caller,
    State(pool): State<PgPool>,
    RawQuery(query): RawQuery,
) -> Result<Json<Vec<Submission>>, StatusCode> {
    store(&pool, &caller)
        .submissions(None, cursor(query)?)
        .await
        .map(Json)
        .map_err(status)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    #[serde(default)]
    full: bool,
    base: Option<String>,
}

async fn versions(
    caller: Caller,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
    RawQuery(query): RawQuery,
) -> Result<Json<Vec<Release>>, StatusCode> {
    store(&pool, &caller)
        .releases(&name, cursor(query)?)
        .await
        .map(Json)
        .map_err(status)
}

fn selection(query: Option<String>) -> Result<Selection, StatusCode> {
    serde_urlencoded::from_str(query.as_deref().unwrap_or_default())
        .map_err(|_| StatusCode::BAD_REQUEST)
}

async fn version(
    caller: Caller,
    State(pool): State<PgPool>,
    Path((name, version)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Result<Json<ReleaseDetail>, StatusCode> {
    let mode = selection(query)?;
    if mode
        .base
        .as_ref()
        .is_some_and(|base| mode.full || base.is_empty() || base.len() > 128)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    store(&pool, &caller)
        .compare_release(&name, &version, mode.full, mode.base.as_deref())
        .await
        .map(Json)
        .map_err(status)
}

async fn detail(
    caller: Caller,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    RawQuery(query): RawQuery,
) -> Result<Json<Review>, StatusCode> {
    let mode = selection(query)?;
    if mode.base.is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    store(&pool, &caller)
        .review(id, mode.full)
        .await
        .map(Json)
        .map_err(status)
}
