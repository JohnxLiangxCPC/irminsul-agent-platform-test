use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::Response,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Fixture, Operation, key};

pub(super) fn routes() -> Router<Fixture> {
    Router::new().nest(
        "/admin/v1/orgs/demo/projects/review",
        Router::new()
            .route("/agents", post(register))
            .route("/agents/{id}", get(status))
            .route("/agents/{id}/validate", post(validate))
            .route("/agents/{id}/publish", post(publish)),
    )
}

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Candidate {
    name: String,
    digest: String,
}

pub(super) struct Registration {
    id: String,
    candidate: Candidate,
    key: String,
    status: &'static str,
}

impl Registration {
    fn view(&self) -> Value {
        json!({"id":self.id, "name":self.candidate.name, "digest":self.candidate.digest,
            "status":self.status, "visibility":"private"})
    }
}

fn publisher(headers: &HeaderMap) -> Result<(), StatusCode> {
    if headers
        .get("x-fixture-actor")
        .is_some_and(|v| v == "publisher")
    {
        Ok(())
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}

async fn register(
    State(f): State<Fixture>,
    h: HeaderMap,
    Json(candidate): Json<Candidate>,
) -> Response {
    f.respond(Operation::Register, |world| {
        publisher(&h)?;
        let key = key(&h)?;
        if let Some(r) = world.registrations.iter().find(|r| r.key == key) {
            return if r.candidate == candidate {
                Ok(r.view())
            } else {
                Err(StatusCode::CONFLICT)
            };
        }
        if candidate.name.trim().is_empty() || candidate.digest.trim().is_empty() {
            return Err(StatusCode::BAD_REQUEST);
        }
        let registration = Registration {
            id: format!("registration-{}", world.registrations.len() + 1),
            candidate,
            key: key.into(),
            status: "registered",
        };
        let result = registration.view();
        world.registrations.push(registration);
        Ok(result)
    })
}

fn revision(f: Fixture, h: HeaderMap, id: String, op: Operation) -> Response {
    f.respond(op, |world| {
        publisher(&h)?;
        let r = world
            .registrations
            .iter_mut()
            .find(|r| r.id == id)
            .ok_or(StatusCode::NOT_FOUND)?;
        match (op, r.status) {
            (Operation::Status, _) => (),
            (Operation::Validate, "registered" | "validated") => r.status = "validated",
            (Operation::Publish, "validated" | "pending") => r.status = "pending",
            _ => return Err(StatusCode::CONFLICT),
        }
        Ok(r.view())
    })
}

async fn status(State(f): State<Fixture>, h: HeaderMap, Path(id): Path<String>) -> Response {
    revision(f, h, id, Operation::Status)
}

async fn validate(State(f): State<Fixture>, h: HeaderMap, Path(id): Path<String>) -> Response {
    revision(f, h, id, Operation::Validate)
}

async fn publish(State(f): State<Fixture>, h: HeaderMap, Path(id): Path<String>) -> Response {
    revision(f, h, id, Operation::Publish)
}
