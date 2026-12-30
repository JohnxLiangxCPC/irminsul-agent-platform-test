//! The server injects an authenticated identity and a verified user client.
//! Preview input cannot select a destination, deployment, actor or credential.
mod runs;
use crate::agents::{Caller, key, status};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Extension, Path, State},
    http::{HeaderMap, StatusCode, header},
    middleware::map_response,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use celestia_client::{Error, Transport, UserClient};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::sync::Arc;
use storage::previews::PreviewStore;
use uuid::Uuid;

pub fn router<T: Transport + Send + Sync + 'static>(pool: PgPool) -> Router {
    Router::new()
        .route("/api/v1/versions/{id}/previews", post(open))
        .route("/api/v1/previews/{id}/tasks", post(submit::<T>))
        .route("/api/v1/runs/{id}", get(runs::read::<T>))
        .route("/api/v1/runs/{id}/cancel", post(runs::cancel::<T>))
        .layer(DefaultBodyLimit::max(96 * 1024))
        .layer(map_response(|mut response: Response| async move {
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            response
        }))
        .with_state(pool)
}

fn request_key(headers: &HeaderMap) -> Result<Uuid, StatusCode> {
    key(headers)?.parse().map_err(|_| StatusCode::BAD_REQUEST)
}

async fn open(
    Caller(identity): Caller,
    State(pool): State<PgPool>,
    Path(version): Path<Uuid>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StatusCode> {
    if !body.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let handle = PreviewStore {
        pool: &pool,
        identity: &identity,
    }
    .open(version, request_key(&headers)?)
    .await
    .map_err(status)?;
    Ok((StatusCode::ACCEPTED, Json(handle)).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Prompt {
    input: String,
    session: Option<storage::memory::controls::Handle>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    platform_task_id: String,
    version_id: Uuid,
    definition_digest: String,
    preview_id: Uuid,
}

fn authorize<T: Transport>(
    client: &UserClient<T>,
    identity: &storage::Identity,
) -> Result<(), StatusCode> {
    let access = client.access();
    if access.scope != identity.scope
        || access.actor != identity.actor
        || access.environment != "sandbox"
        || access.connection_ref != "sandbox"
    {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(())
}

async fn submit<T: Transport + Send + Sync + 'static>(
    Caller(identity): Caller,
    State(pool): State<PgPool>,
    Path(preview): Path<Uuid>,
    enabled: Option<Extension<crate::sessions::SandboxSessions>>,
    client: Option<Extension<Arc<UserClient<T>>>>,
    headers: HeaderMap,
    body: Result<Json<Prompt>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, StatusCode> {
    let Extension(client) = client.ok_or(StatusCode::UNAUTHORIZED)?;
    let Json(body) = body.map_err(|error| error.status())?;
    authorize(&client, &identity)?;
    if body.session.is_some() && enabled.is_none() {
        return Err(StatusCode::FORBIDDEN);
    }
    if body.input.trim().is_empty() || body.input.len() > 65536 || body.input.contains('\0') {
        return Err(StatusCode::BAD_REQUEST);
    }
    let store = PreviewStore {
        pool: &pool,
        identity: &identity,
    };
    let task = store
        .admit_with_memory(preview, request_key(&headers)?, &body.input, body.session)
        .await
        .map_err(status)?;
    let result = client
        .preview(
            &task.pin,
            &task.operation.to_string(),
            (!task.reconcile).then_some(body.input.as_str()),
        )
        .await;
    store
        .record(&task, result.as_ref().ok().map(String::as_str))
        .await
        .map_err(status)?;
    let id = result.map_err(|error| match error {
        Error::Denied => StatusCode::FORBIDDEN,
        Error::NotFound if task.reconcile => StatusCode::SERVICE_UNAVAILABLE,
        Error::NotFound => StatusCode::NOT_FOUND,
        Error::Conflict => StatusCode::CONFLICT,
        Error::Timeout => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::BAD_GATEWAY,
    })?;
    Ok((
        StatusCode::ACCEPTED,
        Json(Receipt {
            platform_task_id: id,
            version_id: task.pin.version_id,
            definition_digest: task.pin.digest,
            preview_id: preview,
        }),
    )
        .into_response())
}
