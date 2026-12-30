//! Read through the authorized Agent Gateway. Only an opaque local reference
//! crosses the browser boundary. No request here can submit another task.
use super::{Shared, UNAVAILABLE, Web, single};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, StatusCode as S, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use celestia_client::{
    Error,
    tasks::{Report, valid_key},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use storage::portal::{
    Account,
    tracking::{CancelReply, Cancellation, PAGE, Task},
};
use tokio::task::JoinSet;
use uuid::Uuid;

pub(super) fn routes() -> Router<Shared> {
    Router::new()
        .route("/portal/v1/tasks", get(list))
        .route("/portal/v1/tasks/{reference}", get(read))
        .route("/portal/v1/tasks/{reference}/cancel", post(cancel))
}

fn storage_status(e: storage::Error) -> S {
    if matches!(e, storage::Error::StaleRevision) {
        return UNAVAILABLE;
    }
    crate::agents::status(e)
}

fn summary(row: &Task, name: &str) -> Value {
    json!({"ref":row.reference,"agentId":row.agent_id,"agentName":name,"submittedAt":row.submitted,"status":row.status})
}

fn detail(task: &Task, name: &str, report: Option<Report>) -> Response {
    let mut data = summary(task, name);
    let mut events = vec![json!({"at":task.submitted,"status":"pending"})];
    if let Some(at) = &task.started {
        events.push(json!({"at":at,"status":"working"}));
    }
    if let Some(at) = &task.cancellation
        && task.cancel_outcome.as_deref() != Some("denied")
    {
        events.push(json!({"at":at,"status":"cancel_requested"}));
    }
    if let Some(at) = &task.finished {
        events.push(json!({"at":at,"status":task.status}));
    }
    data["activity"] = json!(events);
    data["canCancel"] =
        json!(task.platform_task_id.is_some() && !task.terminal() && task.cancellation.is_none());
    let mut headers = HeaderMap::new();
    if let Some(r) = report {
        if let Some(answer) = r.answer {
            data["answer"] = json!(answer);
        }
        if let Some(cost) = r.cost_pending {
            data["costPending"] = json!(cost);
        }
        if let Some(wait) = r.retry_after
            && !task.terminal()
        {
            headers.insert(header::RETRY_AFTER, wait.into());
        }
    }
    (headers, Json(data)).into_response()
}

async fn visible(web: &Web, account: &Account, task: &Task) -> Result<String, S> {
    if let Some(agent) = web
        .visible(account)
        .await?
        .into_iter()
        .find(|a| a.id == task.agent_id)
        && web.manages(account)
    {
        Ok(agent.name)
    } else {
        web.sessions
            .task_failure(account, task, true)
            .await
            .map_err(storage_status)?;
        Err(S::FORBIDDEN)
    }
}

fn binding(web: &Web, account: &Account) -> Result<[u8; 32], S> {
    if !web.manages(account) {
        return Err(S::FORBIDDEN);
    }
    web.task_client(account)
        .map(|(_, binding)| binding)
        .ok_or(S::FORBIDDEN)
}

async fn lookup(
    web: &Web,
    account: &Account,
    reference: &str,
) -> Result<(Task, [u8; 32], String), S> {
    let id = reference.parse().map_err(|_| S::NOT_FOUND)?;
    let scope = binding(web, account)?;
    let task = web
        .sessions
        .owned_task(account, id, &scope)
        .await
        .map_err(storage_status)?;
    let name = visible(web, account, &task).await?;
    Ok((task, scope, name))
}

async fn query(web: &Web, account: &Account, task: &Task) -> Result<Report, S> {
    let (client, _) = web.task_client(account).ok_or(S::FORBIDDEN)?;
    let id = task.platform_task_id.as_deref().ok_or(S::NOT_FOUND)?;
    match client.query(&task.agent_id, id).await {
        Ok(report) => Ok(report),
        Err(e) => {
            let denied = matches!(e, Error::Denied | Error::NotFound | Error::Revoked);
            web.sessions
                .task_failure(account, task, denied)
                .await
                .map_err(storage_status)?;
            Err(if denied { S::FORBIDDEN } else { UNAVAILABLE })
        }
    }
}

async fn read(
    State(web): State<Shared>,
    Extension(account): Extension<Arc<Account>>,
    Path(reference): Path<String>,
) -> Result<Response, S> {
    let (task, scope, name) = lookup(&web, &account, &reference).await?;
    if task.platform_task_id.is_none() {
        // The catalog lookup also crosses a revocation boundary for
        // unconfirmed submissions, even though there is no remote task ID.
        let current = web
            .sessions
            .owned_task(&account, task.reference, &scope)
            .await
            .map_err(storage_status)?;
        return Ok(detail(&current, &name, None));
    }
    let report = query(&web, &account, &task).await?;
    // A role, session or grant can change while the upstream read is running.
    let name = visible(&web, &account, &task).await?;
    let current = web
        .sessions
        .observe_task(
            &account,
            &task,
            &scope,
            report.version,
            report.state,
            report.answer.is_some(),
        )
        .await
        .map_err(storage_status)?;
    Ok(detail(&current, &name, Some(report)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Filter {
    status: Option<String>,
    cursor: Option<String>,
}

fn cursor(web: &Web, account: &Account, status: Option<&str>, id: Uuid) -> String {
    let scope = &account.identity.scope;
    let payload = json!([scope.tenant, scope.project, account.subject, status, id]);
    format!(
        "{id}.{}",
        B64.encode(web.tag("task-page", &payload.to_string()))
    )
}

async fn list(
    State(web): State<Shared>,
    Extension(account): Extension<Arc<Account>>,
    RawQuery(raw): RawQuery,
) -> Result<Response, S> {
    let f: Filter =
        serde_urlencoded::from_str(&raw.unwrap_or_default()).map_err(|_| S::BAD_REQUEST)?;
    let status = f.status.as_deref();
    if let Some(value) = status
        && !matches!(
            value,
            "pending"
                | "working"
                | "cancel_requested"
                | "completed"
                | "failed"
                | "canceled"
                | "unknown"
                | "denied"
        )
    {
        return Err(S::BAD_REQUEST);
    }
    let after = if let Some(token) = f.cursor {
        let id = token
            .split_once('.')
            .and_then(|(id, _)| id.parse::<Uuid>().ok())
            .ok_or(S::BAD_REQUEST)?;
        if token != cursor(&web, &account, status, id) {
            return Err(S::BAD_REQUEST);
        }
        Some(id)
    } else {
        None
    };
    let scope = binding(&web, &account)?;
    let page = || async {
        let agents = web.visible(&account).await?;
        let allowed: Vec<_> = agents.iter().map(|a| a.id.clone()).collect();
        let rows = web
            .sessions
            .history(&account, &scope, &allowed, status, after)
            .await
            .map_err(storage_status)?;
        Ok::<_, S>((rows, agents))
    };
    let (mut rows, mut agents) = page().await?;
    // Only the bounded set of active tasks on this page needs a fresh check.
    // No answers, provider labels or internal event payloads enter the list.
    let mut wait = None;
    if rows
        .iter()
        .take(PAGE)
        .any(|t| !t.terminal() && t.platform_task_id.is_some())
    {
        let mut group = JoinSet::new();
        for task in rows
            .into_iter()
            .take(PAGE)
            .filter(|t| !t.terminal() && t.platform_task_id.is_some())
        {
            let web = web.clone();
            let account = account.clone();
            group.spawn(async move {
                let report = query(&web, &account, &task).await?;
                web.sessions
                    .observe_task(&account, &task, &scope, report.version, report.state, false)
                    .await
                    .map_err(storage_status)?;
                Ok::<_, S>(report.retry_after)
            });
        }
        while let Some(result) = group.join_next().await {
            wait = wait.max(result.map_err(|_| UNAVAILABLE)??);
        }
        (rows, agents) = page().await?;
    }
    let summaries: Vec<_> = rows
        .iter()
        .take(PAGE)
        .filter_map(|task| {
            let name = &agents.iter().find(|a| a.id == task.agent_id)?.name;
            Some(summary(task, name))
        })
        .collect();
    let mut body = json!({"tasks":summaries});
    if rows.len() > PAGE {
        body["nextCursor"] = json!(cursor(&web, &account, status, rows[PAGE - 1].reference));
    }
    let mut headers = HeaderMap::new();
    if let Some(delay) = wait {
        headers.insert(header::RETRY_AFTER, delay.into());
    }
    Ok((headers, Json(body)).into_response())
}

async fn cancel(
    State(web): State<Shared>,
    Extension(account): Extension<Arc<Account>>,
    Path(reference): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, S> {
    let key = single(&headers, "idempotency-key")
        .filter(|key| valid_key(key) && body.is_empty())
        .ok_or(S::BAD_REQUEST)?;
    let (task, scope, _) = lookup(&web, &account, &reference).await?;
    let (client, _) = web.task_client(&account).ok_or(S::FORBIDDEN)?;
    match web
        .sessions
        .request_cancel(&account, &task, &scope, key)
        .await
        .map_err(storage_status)?
    {
        Cancellation::Conflict => return Err(S::CONFLICT),
        Cancellation::Denied => return Err(S::FORBIDDEN),
        Cancellation::Reconcile => (),
        Cancellation::Send => {
            let id = task.platform_task_id.as_deref().ok_or(S::NOT_FOUND)?;
            let result = client.cancel(&task.agent_id, id, key).await;
            let denied = matches!(
                result,
                Err(Error::Denied | Error::Revoked | Error::NotFound)
            );
            let reply = if denied {
                CancelReply::Denied
            } else if result.is_ok() {
                CancelReply::Acknowledged
            } else {
                CancelReply::Unknown
            };
            web.sessions
                .cancel_reply(&account, &task, key, reply)
                .await
                .map_err(storage_status)?;
            if denied {
                return Err(S::FORBIDDEN);
            }
        }
    }
    // A lost reply or a conflict during completion only calls for a status
    // check. This receipt never claims cancellation was successful.
    Ok((S::ACCEPTED, Json(json!({"ref":task.reference}))).into_response())
}
