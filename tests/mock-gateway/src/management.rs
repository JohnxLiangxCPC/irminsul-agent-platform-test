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
            .route("/agents/by-key/{key}", get(lookup))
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
    revision: usize,
    nodes: Vec<Value>,
}

impl Registration {
    fn view(&self) -> Value {
        json!({"id":self.id, "name":self.candidate.name, "digest":self.candidate.digest,
            "status":self.status, "visibility":"private", "operation":self.key,
            "revision":self.revision, "nodes":self.nodes})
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
            revision: world.registrations.len() + 1,
            nodes: Vec::new(),
        };
        let result = registration.view();
        world.registrations.push(registration);
        Ok(result)
    })
}

async fn lookup(State(f): State<Fixture>, h: HeaderMap, Path(key): Path<String>) -> Response {
    f.respond(Operation::LookupRegistration, |world| {
        publisher(&h)?;
        world
            .registrations
            .iter()
            .find(|r| r.key == key)
            .map(Registration::view)
            .ok_or(StatusCode::NOT_FOUND)
    })
}

// Harness-only observations. No HTTP caller can supply a gateway observation
// or add an acknowledgment through the management API.
impl Fixture {
    pub fn observe_runtime_card(&self, card: Value) {
        self.0.lock().unwrap().runtime_card = Some(card);
    }

    pub fn report_node(&self, id: &str, node: &str, accepted: bool) {
        let mut world = self.0.lock().unwrap();
        let r = world.registrations.iter_mut().find(|r| r.id == id).unwrap();
        assert_eq!(r.status, "pending");
        r.nodes.push(json!({"node":node,"accepted":accepted,
            "revision":r.revision,"digest":r.candidate.digest}));
    }
}

fn revision(f: Fixture, h: HeaderMap, id: String, op: Operation, card: Option<Value>) -> Response {
    f.respond(op, |world| {
        publisher(&h)?;
        let r = world
            .registrations
            .iter_mut()
            .find(|r| r.id == id)
            .ok_or(StatusCode::NOT_FOUND)?;
        if op == Operation::Validate
            && r.candidate.name.starts_with("pr-summarizer-preview-")
            && (card.is_none() || card != world.runtime_card)
        {
            return Err(StatusCode::CONFLICT);
        }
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
    revision(f, h, id, Operation::Status, None)
}

async fn validate(
    State(f): State<Fixture>,
    h: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    revision(
        f,
        h,
        id,
        Operation::Validate,
        body.get("agentCard").cloned(),
    )
}

async fn publish(State(f): State<Fixture>, h: HeaderMap, Path(id): Path<String>) -> Response {
    revision(f, h, id, Operation::Publish, None)
}
