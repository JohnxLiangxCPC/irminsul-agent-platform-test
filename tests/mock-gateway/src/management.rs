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
    version: Option<String>,
    expires_at: Option<i64>,
}

fn public(name: &str) -> bool {
    matches!(name, crate::AGENT | contracts::rollout::WORKFLOW)
}

impl Registration {
    fn view(&self) -> Value {
        json!({"id":self.id, "name":self.candidate.name, "digest":self.candidate.digest,
            "status":self.status, "visibility":if public(&self.candidate.name) {"public"}else{"private"}, "operation":self.key,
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

fn target(headers: &HeaderMap) -> bool {
    headers
        .get("x-fixture-environment")
        .is_some_and(|v| v == "target-fixture")
}

async fn register(
    State(f): State<Fixture>,
    h: HeaderMap,
    Json(candidate): Json<Candidate>,
) -> Response {
    f.respond(Operation::Register, |world| {
        publisher(&h)?;
        let key = key(&h)?;
        if target(&h) != public(&candidate.name) {
            return Err(StatusCode::FORBIDDEN);
        }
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
            id: format!(
                "{}-{}",
                if target(&h) { "target" } else { "registration" },
                world.registrations.len() + 1
            ),
            candidate,
            key: key.into(),
            status: "registered",
            revision: world.registrations.len() + 1,
            nodes: Vec::new(),
            version: None,
            expires_at: None,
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
            .find(|r| r.key == key && target(&h) == public(&r.candidate.name))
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

fn revision(f: Fixture, h: HeaderMap, id: String, op: Operation, body: Value) -> Response {
    f.respond(op, |world| {
        publisher(&h)?;
        let r = world
            .registrations
            .iter_mut()
            .find(|r| r.id == id && target(&h) == public(&r.candidate.name))
            .ok_or(StatusCode::NOT_FOUND)?;
        let card = body.get("agentCard");
        if op == Operation::Validate
            && (target(&h) || r.candidate.name.starts_with("pr-summarizer-preview-"))
            && (card.is_none() || card != world.runtime_card.as_ref())
        {
            return Err(StatusCode::CONFLICT);
        }
        if r.candidate.name == contracts::rollout::WORKFLOW
            && op == Operation::Validate
            && body["agentCard"]["name"] != contracts::rollout::WORKFLOW
        {
            return Err(StatusCode::CONFLICT);
        }
        if target(&h) && op == Operation::Validate {
            r.version = body["agentCard"]["version"].as_str().map(str::to_owned);
        }
        match (op, r.status) {
            (Operation::Status, _) => (),
            (Operation::Validate, "registered" | "validated") => r.status = "validated",
            (Operation::Publish, "validated" | "pending") => {
                if r.candidate.name.starts_with("pr-summarizer-preview-") {
                    let expiry = body["expiresAt"].as_i64().ok_or(StatusCode::BAD_REQUEST)?;
                    if r.expires_at.is_some_and(|old| old != expiry) {
                        return Err(StatusCode::CONFLICT);
                    }
                    r.expires_at = Some(expiry);
                }
                r.status = "pending";
            }
            _ => return Err(StatusCode::CONFLICT),
        }
        Ok(r.view())
    })
}

async fn status(State(f): State<Fixture>, h: HeaderMap, Path(id): Path<String>) -> Response {
    revision(f, h, id, Operation::Status, Value::Null)
}

async fn validate(
    State(f): State<Fixture>,
    h: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    revision(f, h, id, Operation::Validate, body)
}

async fn publish(
    State(f): State<Fixture>,
    h: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    revision(f, h, id, Operation::Publish, body)
}

impl crate::World {
    pub(super) fn ready_for_smoke(&self, pin: &contracts::rollout::ReleasePin) -> bool {
        self.ready_for_alias(pin, crate::AGENT)
    }

    pub(super) fn ready_for_alias(
        &self,
        pin: &contracts::rollout::ReleasePin,
        alias: &str,
    ) -> bool {
        use contracts::rollout::NODES;
        self.registrations.iter().any(|r| {
            r.candidate.name == alias
                && r.status == "pending"
                && r.id == pin.registration_id
                && r.version.as_ref() == Some(&pin.version_id.to_string())
                && r.key == pin.job_id.to_string()
                && r.revision as i64 == pin.revision
                && r.candidate.digest == pin.digest
                && r.nodes.len() == NODES.len()
                && NODES.iter().all(|name| {
                    r.nodes.iter().any(|n| {
                        n["node"] == *name
                            && n["accepted"] == true
                            && n["revision"] == pin.revision
                            && n["digest"] == pin.digest
                    })
                })
        })
    }

    pub(super) fn permits(&self, pin: &contracts::rollout::PreviewPin) -> bool {
        use contracts::rollout::NODES;
        use std::time::{SystemTime, UNIX_EPOCH};
        let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
            return false;
        };
        if now.as_millis() + u128::from(self.now_ms) >= pin.expires_at.max(0) as u128 * 1000 {
            return false;
        }
        self.registrations.iter().any(|r| {
            r.id == pin.registration_id
                && r.status == "pending"
                && r.key == pin.job_id.to_string()
                && r.candidate.name == pin.name()
                && r.candidate.digest == pin.digest
                && r.revision as i64 == pin.revision
                && r.expires_at == Some(pin.expires_at)
                && r.nodes.len() == NODES.len()
                && NODES.iter().all(|name| {
                    r.nodes.iter().any(|n| {
                        n["node"] == *name
                            && n["accepted"] == true
                            && n["digest"] == pin.digest
                            && n["revision"] == pin.revision
                    })
                })
        })
    }
}
