//! Private Skill staging and review on the authenticated Studio router.
mod governance;
mod review;
use crate::agents::{Caller, expected_revision, key, status};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use serde::Deserialize;
use sqlx::PgPool;
use storage::skill_drafts::{Comparison, Import, Revision, SkillStore};
use uuid::Uuid;

pub(super) fn routes() -> Router<PgPool> {
    Router::new()
        .merge(review::routes())
        .merge(governance::routes())
        .route("/api/v1/skills", post(create))
        .route("/api/v1/skills/imports/{channel}", post(import_create))
        .route(
            "/api/v1/skills/{name}/imports/{channel}",
            put(import_update),
        )
        .route(
            "/api/v1/skills/{name}/revisions/{revision}/diff",
            get(compare),
        )
        .route("/api/v1/skills/{name}/draft", get(current).put(update))
        .route("/api/v1/skills/{name}/revisions", get(history))
        .route("/api/v1/skills/{name}/revisions/{revision}", get(revision))
}

fn store<'a>(pool: &'a PgPool, caller: &'a Caller) -> SkillStore<'a> {
    SkillStore {
        pool,
        identity: &caller.0,
    }
}

fn request_key(headers: &HeaderMap) -> Result<Uuid, StatusCode> {
    let mut types = headers.get_all(header::CONTENT_TYPE).iter();
    if !types
        .next()
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.split(';').next())
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json"))
        || types.next().is_some()
    {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    key(headers)?.parse().map_err(|_| StatusCode::BAD_REQUEST)
}

fn etag(number: i64) -> [(header::HeaderName, String); 1] {
    [(header::ETAG, format!("\"{number}\""))]
}

async fn create(
    caller: Caller,
    State(pool): State<PgPool>,
    headers: HeaderMap,
    input: Bytes,
) -> Result<Response, StatusCode> {
    let saved = store(&pool, &caller)
        .create(request_key(&headers)?, &input)
        .await
        .map_err(status)?;
    Ok((StatusCode::CREATED, etag(saved.revision), Json(saved)).into_response())
}

async fn update(
    caller: Caller,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
    headers: HeaderMap,
    input: Bytes,
) -> Result<Response, StatusCode> {
    let saved = store(&pool, &caller)
        .update(
            &name,
            expected_revision(&headers)?,
            request_key(&headers)?,
            &input,
        )
        .await
        .map_err(status)?;
    Ok((etag(saved.revision), Json(saved)).into_response())
}

async fn read(
    pool: &PgPool,
    caller: &Caller,
    name: &str,
    number: Option<i64>,
) -> Result<Response, StatusCode> {
    let draft = store(pool, caller)
        .read(name, number)
        .await
        .map_err(status)?;
    Ok((etag(draft.head.revision), Json(draft)).into_response())
}

async fn current(
    caller: Caller,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
) -> Result<Response, StatusCode> {
    read(&pool, &caller, &name, None).await
}

async fn revision(
    caller: Caller,
    State(pool): State<PgPool>,
    Path((name, number)): Path<(String, i64)>,
) -> Result<Response, StatusCode> {
    read(&pool, &caller, &name, Some(number)).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    before: Option<i64>,
}

fn cursor(raw: Option<String>) -> Result<Option<i64>, StatusCode> {
    let page: Page = serde_urlencoded::from_str(raw.as_deref().unwrap_or_default())
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if page.before.is_some_and(|n| n < 1) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(page.before)
}

async fn history(
    caller: Caller,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
    RawQuery(query): RawQuery,
) -> Result<Json<Vec<Revision>>, StatusCode> {
    store(&pool, &caller)
        .history(&name, cursor(query)?)
        .await
        .map(Json)
        .map_err(status)
}

fn channel(value: &str) -> Result<Import, StatusCode> {
    match value {
        "api" => Ok(Import::Api),
        "git" => Ok(Import::Git),
        _ => Err(StatusCode::NOT_FOUND),
    }
}

async fn import_create(
    caller: Caller,
    State(pool): State<PgPool>,
    Path(kind): Path<String>,
    headers: HeaderMap,
    input: Bytes,
) -> Result<Response, StatusCode> {
    let saved = store(&pool, &caller)
        .import(channel(&kind)?, request_key(&headers)?, None, &input)
        .await
        .map_err(status)?;
    Ok((StatusCode::CREATED, etag(saved.revision), Json(saved)).into_response())
}

async fn import_update(
    caller: Caller,
    State(pool): State<PgPool>,
    Path((name, kind)): Path<(String, String)>,
    headers: HeaderMap,
    input: Bytes,
) -> Result<Response, StatusCode> {
    let saved = store(&pool, &caller)
        .import(
            channel(&kind)?,
            request_key(&headers)?,
            Some((&name, expected_revision(&headers)?)),
            &input,
        )
        .await
        .map_err(status)?;
    Ok((etag(saved.revision), Json(saved)).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Baseline {
    base: Option<i64>,
}

async fn compare(
    caller: Caller,
    State(pool): State<PgPool>,
    Path((name, number)): Path<(String, i64)>,
    RawQuery(query): RawQuery,
) -> Result<Json<Comparison>, StatusCode> {
    let Baseline { base } = serde_urlencoded::from_str(query.as_deref().unwrap_or_default())
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if number < 1 || base.is_some_and(|n| n < 1 || n >= number) {
        return Err(StatusCode::BAD_REQUEST);
    }
    store(&pool, &caller)
        .compare(&name, number, base)
        .await
        .map(Json)
        .map_err(status)
}
