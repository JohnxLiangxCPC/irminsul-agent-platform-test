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
use storage::skill_drafts::governance::{Evidence, Impact, Notice, Revocation, Search};

pub(super) fn routes() -> Router<PgPool> {
    Router::new()
        .route(
            "/api/v1/skills/{name}/versions/{version}/revoke",
            post(revoke),
        )
        .route(
            "/api/v1/skills/{name}/versions/{version}/impact",
            get(impact),
        )
        .route("/api/v1/skills/notices", get(notices))
        .route("/api/v1/skills/audit", get(audit))
}

async fn revoke(
    caller: Caller,
    State(pool): State<PgPool>,
    Path((name, version)): Path<(String, String)>,
    headers: HeaderMap,
    input: Bytes,
) -> Result<Json<Revocation>, StatusCode> {
    store(&pool, &caller)
        .revoke(&name, &version, request_key(&headers)?, &input)
        .await
        .map(Json)
        .map_err(status)
}

async fn impact(
    caller: Caller,
    State(pool): State<PgPool>,
    Path((name, version)): Path<(String, String)>,
    RawQuery(raw): RawQuery,
) -> Result<Json<Impact>, StatusCode> {
    store(&pool, &caller)
        .impact(&name, &version, cursor(raw)?)
        .await
        .map(Json)
        .map_err(status)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoticeCursor {
    before: Option<i64>,
    ordinal: Option<i64>,
}

async fn notices(
    caller: Caller,
    State(pool): State<PgPool>,
    RawQuery(raw): RawQuery,
) -> Result<Json<Vec<Notice>>, StatusCode> {
    let page: NoticeCursor = serde_urlencoded::from_str(raw.as_deref().unwrap_or_default())
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let before = match (page.before, page.ordinal) {
        (None, None) => None,
        (Some(seq), Some(ordinal)) if seq > 0 && ordinal > 0 => Some((seq, ordinal)),
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    store(&pool, &caller)
        .notices(before)
        .await
        .map(Json)
        .map_err(status)
}

async fn audit(
    caller: Caller,
    State(pool): State<PgPool>,
    RawQuery(raw): RawQuery,
) -> Result<Json<Vec<Evidence>>, StatusCode> {
    let search: Search = serde_urlencoded::from_str(raw.as_deref().unwrap_or_default())
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if search.before.is_some_and(|n| n < 1)
        || [
            &search.name,
            &search.version,
            &search.event_type,
            &search.actor,
        ]
        .into_iter()
        .flatten()
        .any(|s| s.trim().is_empty() || s.len() > 256 || s.chars().any(char::is_control))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    store(&pool, &caller)
        .audit(&search)
        .await
        .map(Json)
        .map_err(status)
}
