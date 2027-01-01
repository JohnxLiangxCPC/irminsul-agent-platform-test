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
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{net::SocketAddr, sync::Arc};
use storage::{
    Identity,
    releases::{
        Receipt, ReleaseStore, Request,
        promotion::{Command, FixtureTarget},
        rollout::workflow::{Change, Target},
    },
};
use uuid::Uuid;

struct Context<T = FixtureTarget> {
    pool: PgPool,
    runtime: SocketAddr,
    target: T,
}

pub fn fixture(pool: PgPool, runtime: SocketAddr, target: FixtureTarget) -> Router {
    protected(
        Router::new()
            .route("/api/v1/versions/{id}/private-review", get(private_review))
            .route(
                "/api/v1/versions/{id}/private-approvals",
                post(private_approve),
            )
            .route("/api/v1/versions/{id}/private-jobs", post(private_queue))
            .route("/api/v1/releases", get(list))
            .route("/api/v1/releases/{id}", get(read))
            .route("/api/v1/releases/{id}/rollback", post(rollback))
            .route("/api/v1/versions/{id}/release-review", get(review))
            .route("/api/v1/versions/{id}/releases", post(approve))
            .with_state(Arc::new(Context {
                pool,
                runtime,
                target,
            })),
    )
}

/// Only the isolated publisher composition supplies the reviewed workflow profile.
pub fn workflow_fixture(pool: PgPool, runtime: SocketAddr, target: Target) -> Router {
    protected(
        Router::new()
            .route(
                "/api/v1/workflow-releases/{id}",
                get(workflow_review).post(workflow_approve),
            )
            .route(
                "/api/v1/workflow-releases/{id}/rollback/{source}",
                get(workflow_review).post(workflow_approve),
            )
            .with_state(Arc::new(Context {
                pool,
                runtime,
                target,
            })),
    )
}

fn protected(router: Router) -> Router {
    router
        .layer(DefaultBodyLimit::max(1024))
        .layer(map_response(|mut response: Response| async move {
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            response
        }))
}

impl<T> Context<T> {
    fn store<'a>(&'a self, identity: &'a Identity) -> ReleaseStore<'a> {
        ReleaseStore {
            pool: &self.pool,
            identity,
            runtime: self.runtime,
        }
    }
}

impl Context {
    async fn execute(
        &self,
        identity: &Identity,
        command: Command<'_>,
    ) -> Result<Json<Value>, StatusCode> {
        self.store(identity)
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

async fn private_review(
    Caller(who): Caller,
    State(s): State<Arc<Context>>,
    Path(version): Path<Uuid>,
) -> Result<Json<Value>, StatusCode> {
    let Receipt::Review(review) = s
        .store(&who)
        .apply(version, Request::Review)
        .await
        .map_err(status)?
    else {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    };
    // The digest binds the full manifest. Keep runtime URLs and sandbox inputs server-side.
    let m = review.manifest();
    let expires_at = suggested_expiry()?;
    Ok(Json(json!({
        "versionId":version,"definitionDigest":m["definitionDigest"],"reviewDigest":review.digest(),
        "bindingDigest":m["bindingDigest"],"tenant":m["tenant"],"project":m["project"],
        "environment":m["environment"],"target":m["target"],"alias":m["alias"],
        "action":m["action"],"visibility":m["visibility"],"requiredNodes":m["requiredNodes"],
        "registrationName":m["registration"]["name"],"agentName":m["agentCard"]["name"],
        "changedFields":m["diff"]["changedDefinitionFields"],"baseline":m["diff"]["baseline"],
        "expiresAt":expires_at
    })))
}

async fn private_approve(
    Caller(who): Caller,
    State(s): State<Arc<Context>>,
    Path(version): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<Approval>,
) -> Result<Json<Value>, StatusCode> {
    let request = Request::Approve {
        key: key(&headers)?
            .parse()
            .map_err(|_| StatusCode::BAD_REQUEST)?,
        review_digest: &body.review_digest,
        expires_at: body.expires_at,
    };
    let Receipt::Approved(id) = s
        .store(&who)
        .apply(version, request)
        .await
        .map_err(status)?
    else {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    };
    Ok(Json(
        json!({"versionId":version,"approvalId":id,"reviewDigest":body.review_digest,"expiresAt":body.expires_at}),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Queue {
    approval_id: Uuid,
}

async fn private_queue(
    Caller(who): Caller,
    State(s): State<Arc<Context>>,
    Path(version): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<Queue>,
) -> Result<(StatusCode, Json<Value>), StatusCode> {
    let request = Request::Queue {
        key: key(&headers)?
            .parse()
            .map_err(|_| StatusCode::BAD_REQUEST)?,
        approval_id: body.approval_id,
    };
    let Receipt::Queued(id) = s
        .store(&who)
        .apply(version, request)
        .await
        .map_err(status)?
    else {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    };
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"versionId":version,"approvalId":body.approval_id,"jobId":id})),
    ))
}

fn suggested_expiry() -> Result<u64, StatusCode> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .as_secs()
        + 600)
}

#[derive(Deserialize)]
struct WorkflowPath {
    id: Uuid,
    source: Option<Uuid>,
}

impl WorkflowPath {
    fn change(&self) -> Change {
        Change {
            version: self.id,
            rollback: self.source,
        }
    }
}

async fn workflow_review(
    Caller(who): Caller,
    State(s): State<Arc<Context<Target>>>,
    Path(path): Path<WorkflowPath>,
) -> Result<Json<Value>, StatusCode> {
    let review = s
        .store(&who)
        .review_workflow(path.change(), &s.target)
        .await
        .map_err(status)?;
    // The workflow manifest is the same redacted evidence used by the CLI.
    Ok(Json(json!({
        "reviewDigest": review.digest(), "manifest": review.manifest(), "expiresAt": suggested_expiry()?
    })))
}

async fn workflow_approve(
    Caller(who): Caller,
    State(s): State<Arc<Context<Target>>>,
    Path(path): Path<WorkflowPath>,
    headers: HeaderMap,
    Json(body): Json<Approval>,
) -> Result<(StatusCode, Json<Value>), StatusCode> {
    let key = key(&headers)?
        .parse()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let job = s
        .store(&who)
        .approve_workflow(
            path.change(),
            &s.target,
            &body.review_digest,
            body.expires_at,
            key,
        )
        .await
        .map_err(status)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "versionId": path.id, "rollbackOf": path.source, "jobId": job,
            "reviewDigest": body.review_digest, "expiresAt": body.expires_at
        })),
    ))
}
