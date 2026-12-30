use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{AGENT, Fixture, Operation, World, actor, key};
mod private;
use private::PrivateRoute;

pub(super) fn routes() -> Router<Fixture> {
    Router::new()
        .route("/api/v1/agents", get(agents))
        .route("/api/v1/tasks", post(submit))
        .route("/api/v1/tasks/{id}", get(task))
        .route("/api/v1/tasks/{id}/cancel", post(cancel))
}

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Request {
    agent: String,
    input: String,
}

pub(super) struct Task {
    id: String,
    owner: String,
    key: String,
    request: Request,
    created_ms: u64,
    cancelled: bool,
    dispatch_closed: bool,
    runtime_id: Option<String>,
}

impl Task {
    fn view(&self) -> Value {
        json!({"id": self.id, "agent": self.request.agent, "createdAtMs": self.created_ms,
            "status": if self.cancelled { "cancelled" } else { "submitted" }})
    }
}

impl World {
    fn task(&mut self, headers: &HeaderMap, id: &str) -> Result<&mut Task, StatusCode> {
        let owner = actor(headers)?;
        self.tasks
            .iter_mut()
            .find(|t| t.owner == owner && t.id == id)
            .ok_or(StatusCode::NOT_FOUND)
    }

    pub(super) fn delegated_task(&self, headers: &HeaderMap) -> Result<&str, StatusCode> {
        let owner = actor(headers)?;
        let id = headers.get("x-fixture-task").and_then(|v| v.to_str().ok());
        if self.no_delegation {
            return Err(StatusCode::FORBIDDEN);
        }
        self.tasks
            .iter()
            .find(|t| {
                Some(t.id.as_str()) == id && t.owner == owner && !t.cancelled && !t.dispatch_closed
            })
            .map(|t| t.id.as_str())
            .ok_or(StatusCode::FORBIDDEN)
    }
}

async fn agents(State(f): State<Fixture>, h: HeaderMap) -> Response {
    f.respond(Operation::ListAgents, |_| {
        actor(&h)?;
        Ok(json!({"agents":[{"id":AGENT}]}))
    })
}

async fn submit(
    State(f): State<Fixture>,
    h: HeaderMap,
    route: Option<Extension<PrivateRoute>>,
    Json(req): Json<Request>,
) -> Response {
    let mut pending = None;
    let response = f.respond(Operation::SubmitTask, |world| {
        let owner = actor(&h)?;
        let key = key(&h)?;
        if route.is_some() && (owner != "alice" || world.no_delegation) {
            return Err(StatusCode::FORBIDDEN);
        }
        let task = if let Some(t) = world
            .tasks
            .iter()
            .find(|t| t.owner == owner && t.key == key)
        {
            if t.request != req {
                return Err(StatusCode::CONFLICT);
            }
            t
        } else {
            if req.agent != AGENT || req.input.trim().is_empty() {
                return Err(StatusCode::BAD_REQUEST);
            }
            let i = world.tasks.len();
            world.tasks.push(Task {
                id: format!("task-{}", i + 1),
                request: req,
                owner: owner.into(),
                key: key.into(),
                created_ms: world.now_ms,
                cancelled: false,
                dispatch_closed: false,
                runtime_id: None,
            });
            &world.tasks[i]
        };
        if route.is_some() && !task.cancelled && task.runtime_id.is_none() {
            pending = Some((
                task.id.clone(),
                task.owner.clone(),
                task.request.input.clone(),
            ));
        }
        Ok(task.view())
    });
    // LostReply runs the admission callback but drops the acknowledgement.
    // Forward admitted work even when that reply will be a timeout.
    if let (Some(Extension(route)), Some((id, owner, text))) = (route, pending)
        && let Err(status) = route.forward(&f, id, owner, text).await
    {
        return ([("x-fixture-revision", crate::REVISION)], status).into_response();
    }
    response
}

async fn task(State(f): State<Fixture>, Path(id): Path<String>, h: HeaderMap) -> Response {
    f.respond(Operation::GetTask, |world| Ok(world.task(&h, &id)?.view()))
}

async fn cancel(State(f): State<Fixture>, Path(id): Path<String>, h: HeaderMap) -> Response {
    f.respond(Operation::CancelTask, |world| {
        let task = world.task(&h, &id)?;
        task.cancelled = true;
        Ok(task.view())
    })
}
