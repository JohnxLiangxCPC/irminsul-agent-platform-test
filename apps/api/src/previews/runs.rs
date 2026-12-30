//! Status and final text always come from the owning gateway task. Runtime
//! evidence is only the redacted timeline associated with that exact receipt.
use super::*;
use crate::sessions::SandboxSessions;
use celestia_client::{TaskState, TaskView};
use storage::{
    Identity,
    previews::{Activity, RunAccess, RunDefinition},
};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Reference {
    platform_task_id: String,
    run_id: Uuid,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Run {
    #[serde(flatten)]
    reference: Reference,
    definition: RunDefinition,
    operation_id: Uuid,
    version_id: Uuid,
    definition_digest: String,
    expires_at: i64,
    status: TaskState,
    answer: Option<String>,
    charge_status: &'static str,
    activity: Vec<Activity>,
}

async fn gateway<T: Transport>(
    client: &UserClient<T>,
    access: &RunAccess,
    cancel: bool,
) -> Result<TaskView, Error> {
    let original = access.submission().to_string();
    let mut task = client.task(access.task_id()).await?;
    if !task.matches_preview(access.pin(), &original) {
        return Err(Error::Malformed);
    }
    if cancel && matches!(task.status, TaskState::Submitted | TaskState::Working) {
        if !access.send_cancel() {
            // An earlier attempt has no confirmed outcome. Never infer success.
            return Err(Error::Conflict);
        }
        task = client.cancel(access.task_id()).await?;
        if !task.matches_preview(access.pin(), &original) {
            return Err(Error::Malformed);
        }
    }
    Ok(task)
}

async fn inspect<T: Transport>(
    pool: &PgPool,
    identity: &Identity,
    client: Option<Extension<Arc<UserClient<T>>>>,
    id: &str,
    key: Option<Uuid>,
    sessions: bool,
) -> Result<Run, StatusCode> {
    let Extension(client) = client.ok_or(StatusCode::UNAUTHORIZED)?;
    authorize(&client, identity)?;
    let store = PreviewStore { pool, identity };
    let access = store
        .authorize_run(id, key, sessions)
        .await
        .map_err(status)?;
    let result = gateway(&client, &access, key.is_some()).await;
    let activity = store
        .finish_run(&access, result.is_ok())
        .await
        .map_err(status)?;
    let task = result.map_err(|error| match error {
        Error::Denied => StatusCode::FORBIDDEN,
        Error::NotFound => StatusCode::NOT_FOUND,
        Error::Conflict => StatusCode::CONFLICT,
        Error::Timeout => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::BAD_GATEWAY,
    })?;
    let terminal = match task.status {
        TaskState::Completed => Some("run_completed"),
        TaskState::Failed => Some("run_failed"),
        TaskState::Cancelled => Some("run_cancelled"),
        TaskState::Unknown => Some("run_unknown"),
        _ => None,
    };
    if let Some(kind) = terminal
        && activity.last().is_none_or(|e| e.kind != kind)
    {
        return Err(StatusCode::BAD_GATEWAY);
    }
    Ok(Run {
        reference: Reference {
            platform_task_id: task.id,
            run_id: access.run_id(),
        },
        operation_id: access.submission(),
        version_id: access.pin().version_id,
        definition_digest: access.pin().digest.clone(),
        expires_at: access.pin().expires_at,
        definition: access.into_definition(),
        status: task.status,
        answer: task.answer,
        // The fixture has no settlement feed. Completion is not a zero charge.
        charge_status: "pending",
        activity,
    })
}

pub(super) async fn read<T: Transport + Send + Sync + 'static>(
    Caller(identity): Caller,
    State(pool): State<PgPool>,
    Path(id): Path<String>,
    client: Option<Extension<Arc<UserClient<T>>>>,
    sessions: Option<Extension<SandboxSessions>>,
) -> Result<Response, StatusCode> {
    let run = inspect(&pool, &identity, client, &id, None, sessions.is_some()).await?;
    Ok(Json(run).into_response())
}

pub(super) async fn cancel<T: Transport + Send + Sync + 'static>(
    Caller(identity): Caller,
    State(pool): State<PgPool>,
    Path(id): Path<String>,
    client: Option<Extension<Arc<UserClient<T>>>>,
    sessions: Option<Extension<SandboxSessions>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StatusCode> {
    if !body.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let run = inspect(
        &pool,
        &identity,
        client,
        &id,
        Some(request_key(&headers)?),
        sessions.is_some(),
    )
    .await?;
    // The reference is stable across replays. Query for the current outcome,
    // which can still be running or can have won a race with cancellation.
    Ok((StatusCode::ACCEPTED, Json(run.reference)).into_response())
}
