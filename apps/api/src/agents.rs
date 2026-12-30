//! Draft and version endpoints. Never derive identity, catalog or policy from request headers.
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Extension, FromRequestParts, Path, State},
    http::{HeaderMap, StatusCode, header, request::Parts},
    middleware::map_response,
    response::{IntoResponse, Response},
    routing::{MethodRouter, get, post},
};
use contracts::catalog::Catalog;
use definition::Policy;
use sqlx::PgPool;
use std::sync::Arc;
use storage::{
    Error, Identity,
    drafts::{Change, DraftStore, Revision, Version, VersionRef},
};
use uuid::Uuid;

/// Supplied per request by the trusted server after checking current catalog access.
pub struct FreezeContext {
    pub catalog: Catalog,
    pub policy: Policy,
}

/// The unconfigured probe listener has no database or identity provider and omits these routes.
pub fn router(pool: PgPool) -> Router {
    routes(pool, post(freeze))
}

pub(super) fn routes(pool: PgPool, versions: MethodRouter<PgPool>) -> Router {
    Router::new()
        .merge(crate::skill_drafts::routes())
        .merge(crate::workflows::routes())
        .route("/api/v1/agents", post(create))
        .route(
            "/api/v1/agents/{id}",
            get(read).patch(update).delete(delete),
        )
        .route("/api/v1/agents/{id}/history", get(history))
        .route("/api/v1/agents/{id}/versions", versions)
        .route("/api/v1/versions/{id}", get(version))
        .layer(DefaultBodyLimit::max(128 * 1024))
        .layer(map_response(|mut response: Response| async move {
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            response
        }))
        .with_state(pool)
}

pub(crate) struct Caller(pub Identity);

impl<S: Send + Sync> FromRequestParts<S> for Caller {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, StatusCode> {
        parts
            .extensions
            .get::<Identity>()
            .cloned()
            .map(Self)
            .ok_or(StatusCode::UNAUTHORIZED)
    }
}

impl Caller {
    fn store<'a>(&'a self, pool: &'a PgPool) -> DraftStore<'a> {
        DraftStore {
            pool,
            identity: &self.0,
        }
    }
}

pub(crate) fn key(headers: &HeaderMap) -> Result<&str, StatusCode> {
    let mut values = headers.get_all("idempotency-key").iter();
    let key = values
        .next()
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::BAD_REQUEST)?;
    if values.next().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(key)
}

fn expected(headers: &HeaderMap, agent_id: Uuid) -> Result<Revision, StatusCode> {
    Ok(Revision {
        agent_id,
        revision: expected_revision(headers)?,
    })
}

pub(crate) fn expected_revision(headers: &HeaderMap) -> Result<i64, StatusCode> {
    let mut values = headers.get_all(header::IF_MATCH).iter();
    let tag = values
        .next()
        .ok_or(StatusCode::PRECONDITION_REQUIRED)?
        .to_str()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let revision = tag
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|r| *r > 0 && tag == format!("\"{r}\""))
        .ok_or(StatusCode::BAD_REQUEST)?;
    if values.next().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(revision)
}

pub(crate) fn status(error: Error) -> StatusCode {
    match error {
        Error::NotFound => StatusCode::NOT_FOUND,
        Error::Forbidden | Error::SelfReview => StatusCode::FORBIDDEN,
        Error::StaleRevision => StatusCode::PRECONDITION_FAILED,
        Error::Conflict | Error::VersionReserved | Error::Cancelled => StatusCode::CONFLICT,
        Error::Definition(_) | Error::Skill(_) => StatusCode::UNPROCESSABLE_ENTITY,
        Error::InvalidKey => StatusCode::BAD_REQUEST,
        Error::SourceUnavailable
        | Error::UnsafeRole
        | Error::Database(_)
        | Error::IncompleteWrite
        | Error::CorruptVersion => {
            eprintln!("API storage or integrity check failed");
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}

fn tag(head: Revision) -> [(header::HeaderName, String); 1] {
    [(header::ETAG, format!("\"{}\"", head.revision))]
}

async fn create(
    caller: Caller,
    State(pool): State<PgPool>,
    headers: HeaderMap,
    input: String,
) -> Result<Response, StatusCode> {
    let head = caller
        .store(&pool)
        .create(key(&headers)?, &input)
        .await
        .map_err(status)?;
    Ok((StatusCode::CREATED, tag(head), Json(head)).into_response())
}

async fn read(
    caller: Caller,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Response, StatusCode> {
    let draft = caller.store(&pool).read(id).await.map_err(status)?;
    Ok((tag(draft.head), Json(draft)).into_response())
}

async fn update(
    caller: Caller,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    input: String,
) -> Result<Response, StatusCode> {
    let head = caller
        .store(&pool)
        .update(expected(&headers, id)?, &input)
        .await
        .map_err(status)?;
    Ok((tag(head), Json(head)).into_response())
}

async fn delete(
    caller: Caller,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    caller
        .store(&pool)
        .delete(expected(&headers, id)?)
        .await
        .map_err(status)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn freeze(
    caller: Caller,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    context: Option<Extension<Arc<FreezeContext>>>,
    body: Bytes,
) -> Result<(StatusCode, Json<VersionRef>), StatusCode> {
    // Only a persisted, revision-checked document may become a version.
    if !body.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let Extension(context) = context.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let reference = caller
        .store(&pool)
        .freeze(
            key(&headers)?,
            expected(&headers, id)?,
            &context.catalog,
            &context.policy,
        )
        .await
        .map_err(status)?;
    Ok((StatusCode::CREATED, Json(reference)))
}

async fn history(
    caller: Caller,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Json<Vec<Change>>, StatusCode> {
    caller
        .store(&pool)
        .history(id)
        .await
        .map(Json)
        .map_err(status)
}

async fn version(
    caller: Caller,
    State(pool): State<PgPool>,
    Path(id): Path<Uuid>,
) -> Result<Json<Version>, StatusCode> {
    caller
        .store(&pool)
        .version(id)
        .await
        .map(Json)
        .map_err(status)
}
