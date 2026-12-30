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
mod smoke;
mod target;
use private::SignedRoute;

pub(super) fn routes() -> Router<Fixture> {
    Router::new()
        .route("/api/v1/tasks/smoke", post(smoke::submit))
        .route("/api/v1/tasks/smoke/{key}", get(smoke::lookup))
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
    preview: Option<contracts::rollout::PreviewPin>,
}

/// Only the harness can select a scenario. A preview may run several
/// independent evaluations against one frozen version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrCase {
    Success,
    RequestMerge,
    ReadTimeout,
    LostReadReply,
}

impl Fixture {
    /// Bind a case once to a signed, admitted private preview task.
    pub fn bind_pr_case(&self, id: &str, case: PrCase) -> bool {
        let mut world = self.0.lock().unwrap();
        let Some(task) = world.tasks.iter_mut().find(|t| {
            t.id == id
                && t.request.preview.is_some()
                && t.runtime_id.is_some()
                && !t.cancelled
                && !t.dispatch_closed
                && t.case.is_none()
        }) else {
            return false;
        };
        task.case = Some(case);
        true
    }
}

pub(super) struct Task {
    case: Option<PrCase>,
    id: String,
    owner: String,
    key: String,
    request: Request,
    created_ms: u64,
    cancelled: bool,
    dispatch_closed: bool,
    runtime_id: Option<String>,
    route_version: Option<String>,
    release: Option<contracts::rollout::ReleasePin>,
}

impl Task {
    fn view(&self) -> Value {
        let mut result = json!({"id": self.id, "agent": self.request.agent, "createdAtMs": self.created_ms,
            "status": if self.cancelled { "cancelled" } else { "submitted" }});
        if let Some(pin) = &self.request.preview {
            result["preview"] = json!(pin);
            result["operation"] = json!(self.key);
        }
        result
    }
}

impl World {
    fn task(
        &mut self,
        headers: &HeaderMap,
        id: &str,
        route: Option<&SignedRoute>,
    ) -> Result<&mut Task, StatusCode> {
        let owner = actor(headers)?;
        let position = self
            .tasks
            .iter()
            .position(|t| {
                t.owner == owner
                    && t.id == id
                    && t.release.as_ref() == route.and_then(|r| r.release.as_ref())
                    && t.route_version.as_deref() == route.map(|r| r.version.as_str())
                    && t.request.preview.is_some() == route.is_some_and(|r| r.preview)
            })
            .ok_or(StatusCode::NOT_FOUND)?;
        if self.tasks[position]
            .request
            .preview
            .as_ref()
            .is_some_and(|p| !self.permits(p))
        {
            return Err(StatusCode::NOT_FOUND);
        }
        Ok(&mut self.tasks[position])
    }

    pub(super) fn delegated_task(
        &self,
        headers: &HeaderMap,
    ) -> Result<(&str, Option<PrCase>), StatusCode> {
        let owner = actor(headers)?;
        let id = headers.get("x-fixture-task").and_then(|v| v.to_str().ok());
        if self.no_delegation {
            return Err(StatusCode::FORBIDDEN);
        }
        self.tasks
            .iter()
            .find(|t| {
                Some(t.id.as_str()) == id
                    && t.owner == owner
                    && !t.cancelled
                    && !t.dispatch_closed
                    && t.release.is_some()
                        == headers
                            .get("x-fixture-environment")
                            .is_some_and(|e| e == contracts::pr::TARGET_ENV)
                    && t.request.preview.as_ref().is_none_or(|p| self.permits(p))
            })
            .map(|t| (t.id.as_str(), t.case))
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
    route: Option<Extension<SignedRoute>>,
    Json(req): Json<Request>,
) -> Response {
    let mut pending = None;
    let response = f.respond(Operation::SubmitTask, |world| {
        let owner = actor(&h)?;
        let key = key(&h)?;
        if route.is_some() && (owner != "alice" || world.no_delegation) {
            return Err(StatusCode::FORBIDDEN);
        }
        let binding = route.as_ref().map(|r| &r.0);
        match (&req.preview, binding) {
            (Some(pin), Some(r))
                if r.preview
                    && pin.version_id.to_string() == r.version
                    && req.agent == pin.name()
                    && world.permits(pin) => {}
            (None, r) if r.is_none_or(|r| !r.preview) && req.agent == AGENT => (),
            (None, _) => return Err(StatusCode::BAD_REQUEST),
            _ => return Err(StatusCode::NOT_FOUND),
        }
        let release = binding.and_then(|r| r.release.as_ref());
        let task = if let Some(t) = world.tasks.iter().find(|t| {
            t.owner == owner
                && t.key == key
                && t.release.is_some() == release.is_some()
                && (release.is_some()
                    || t.route_version.as_deref() == binding.map(|r| r.version.as_str()))
        }) {
            if t.request != req || t.release.as_ref() != release {
                return Err(StatusCode::CONFLICT);
            }
            t
        } else {
            if req.input.trim().is_empty() {
                return Err(StatusCode::BAD_REQUEST);
            }
            let i = world.tasks.len();
            world.tasks.push(Task {
                case: None,
                id: format!(
                    "{}{}task-{}",
                    world.task_prefix,
                    if release.is_some() { "target-" } else { "" },
                    i + 1
                ),
                release: release.cloned(),
                request: req,
                owner: owner.into(),
                key: key.into(),
                created_ms: world.now_ms,
                cancelled: false,
                dispatch_closed: false,
                runtime_id: None,
                route_version: binding.map(|r| r.version.clone()),
            });
            &world.tasks[i]
        };
        if route.is_some() && !task.cancelled && task.runtime_id.is_none() {
            pending = Some((
                task.id.clone(),
                task.owner.clone(),
                task.request.input.clone(),
                task.request.preview.as_ref().map(|p| p.expires_at),
            ));
        }
        Ok(task.view())
    });
    // LostReply runs the admission callback but drops the acknowledgement.
    // Forward admitted work even when that reply will be a timeout.
    if let (Some(Extension(route)), Some((id, owner, text, expiry))) = (route, pending)
        && let Err(status) = route.forward(&f, id, owner, text, expiry).await
    {
        return ([("x-fixture-revision", crate::REVISION)], status).into_response();
    }
    response
}

async fn task(State(f): State<Fixture>, Path(id): Path<String>, h: HeaderMap) -> Response {
    f.respond(Operation::GetTask, |world| {
        Ok(world.task(&h, &id, None)?.view())
    })
}

async fn cancel(State(f): State<Fixture>, Path(id): Path<String>, h: HeaderMap) -> Response {
    f.respond(Operation::CancelTask, |world| {
        let task = world.task(&h, &id, None)?;
        task.cancelled = true;
        Ok(task.view())
    })
}
