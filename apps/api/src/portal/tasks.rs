//! A Portal receipt only identifies a confirmed, owner-bound submission.
use super::{Shared, Web, directory::valid_id, single};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use celestia_client::{
    Error,
    tasks::{valid_key, valid_text},
};
use serde::Deserialize;
use serde_json::json;
use std::{sync::Arc, time::Duration};
use storage::portal::{
    Account,
    submissions::{Admission, Outcome},
};
use uuid::Uuid;

pub(super) fn routes() -> Router<Shared> {
    Router::new().route(
        "/portal/v1/tasks",
        post(submit).layer(DefaultBodyLimit::max(32 * 1024)),
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Submission {
    agent_id: String,
    input: String,
}

fn failure(status: StatusCode, code: &'static str) -> Response {
    (status, Json(json!({"code":code}))).into_response()
}

fn receipt(reference: Uuid) -> Response {
    (StatusCode::ACCEPTED, Json(json!({"ref":reference}))).into_response()
}

fn storage_error(error: storage::Error) -> Response {
    failure(crate::agents::status(error), "unconfirmed")
}

async fn reject(
    web: &Web,
    account: &Account,
    status: StatusCode,
    code: &'static str,
) -> Result<Response, Response> {
    web.sessions
        .reject_submission(account, code)
        .await
        .map_err(storage_error)?;
    Ok(failure(status, code))
}

async fn submit(
    State(web): State<Shared>,
    Extension(account): Extension<Arc<Account>>,
    headers: HeaderMap,
    body: Result<Json<Submission>, JsonRejection>,
) -> Result<Response, Response> {
    use StatusCode as S;
    let Some(key) = single(&headers, "idempotency-key").filter(|s| valid_key(s)) else {
        return reject(&web, &account, S::BAD_REQUEST, "invalid_key").await;
    };
    let Ok(Json(task)) = body else {
        return reject(&web, &account, S::BAD_REQUEST, "invalid_request").await;
    };
    if !valid_id(&task.agent_id) || !valid_text(&task.input) {
        return reject(&web, &account, S::BAD_REQUEST, "invalid_request").await;
    }
    let Some((client, binding)) = web.task_client(&account) else {
        return reject(&web, &account, S::FORBIDDEN, "denied").await;
    };
    let cards = web
        .visible(&account)
        .await
        .map_err(|status| failure(status, "discovery_failed"))?;
    match cards.iter().find(|a| a.id == task.agent_id) {
        None => return reject(&web, &account, S::NOT_FOUND, "not_visible").await,
        Some(card) if !card.accepts_text => {
            return reject(&web, &account, S::UNPROCESSABLE_ENTITY, "unsupported").await;
        }
        _ => (),
    }
    let admission = web
        .sessions
        .reserve_submission(&account, key, &task.agent_id, &task.input, &binding)
        .await
        .map_err(storage_error)?;
    let lease = match admission {
        Admission::Accepted(id) => return Ok(receipt(id)),
        Admission::Conflict => return Ok(failure(S::CONFLICT, "key_conflict")),
        Admission::Denied => return Ok(failure(S::FORBIDDEN, "denied")),
        Admission::Unknown => return Ok(failure(S::SERVICE_UNAVAILABLE, "binding_changed")),
        Admission::RateLimited => return Ok(failure(S::TOO_MANY_REQUESTS, "rate_limit")),
        Admission::Pending(id) => {
            // A racing click may wait briefly for the first receipt. It never
            // takes a new lease or dispatches another request.
            for delay in [40, 80, 160, 320, 640] {
                tokio::time::sleep(Duration::from_millis(delay)).await;
                if web
                    .sessions
                    .confirmed(&account, id)
                    .await
                    .map_err(storage_error)?
                {
                    return Ok(receipt(id));
                }
            }
            return Ok(failure(S::SERVICE_UNAVAILABLE, "pending"));
        }
        Admission::Dispatch(lease) => lease,
    };
    let reference = lease.reference();
    let result = client.submit(&task.agent_id, &task.input, key).await;
    let (outcome, response) = match result {
        Ok(ref platform) => (Outcome::Accepted(platform), receipt(reference)),
        Err(Error::Denied | Error::Revoked | Error::NotFound) => {
            (Outcome::Denied, failure(S::FORBIDDEN, "denied"))
        }
        Err(Error::Conflict) => (Outcome::Conflict, failure(S::CONFLICT, "key_conflict")),
        Err(Error::RateLimited) => (
            Outcome::RateLimited,
            failure(S::TOO_MANY_REQUESTS, "rate_limit"),
        ),
        Err(_) => (
            Outcome::Unknown,
            failure(S::SERVICE_UNAVAILABLE, "unconfirmed"),
        ),
    };
    web.sessions
        .finish_submission(&account, lease, outcome)
        .await
        .map_err(storage_error)?;
    Ok(response)
}
