use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::Response,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{AGENT, Fixture, Operation, World, actor, key};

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
            .find(|t| Some(t.id.as_str()) == id && t.owner == owner && !t.cancelled)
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

async fn submit(State(f): State<Fixture>, h: HeaderMap, Json(req): Json<Request>) -> Response {
    f.respond(Operation::SubmitTask, |world| {
        let owner = actor(&h)?;
        let key = key(&h)?;
        if let Some(t) = world
            .tasks
            .iter()
            .find(|t| t.owner == owner && t.key == key)
        {
            return if req == t.request {
                Ok(t.view())
            } else {
                Err(StatusCode::CONFLICT)
            };
        }
        if req.agent != AGENT || req.input.trim().is_empty() {
            return Err(StatusCode::BAD_REQUEST);
        }
        let task = Task {
            id: format!("task-{}", world.tasks.len() + 1),
            request: req,
            owner: owner.into(),
            key: key.into(),
            created_ms: world.now_ms,
            cancelled: false,
        };
        let result = task.view();
        world.tasks.push(task);
        Ok(result)
    })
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
