//! Synthetic gateway doubles. Each test owns an isolated fixture and virtual clock.
//! Only the test harness has access to controls. Routers expose no control endpoints.

mod agent;
mod catalog;
mod inference;
mod management;

pub use contracts::pr::PrCase;

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::Value;

pub const REVISION: &str = "gateway-v1";
pub const AGENT: &str = "pr-summarizer";
pub const MODEL: &str = "review-fast";
pub const READ_TOOL: &str = "github__read_pr";

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Operation {
    ListAgents,
    SubmitTask,
    GetTask,
    CancelTask,
    ListModels,
    Chat,
    Initialize,
    ListTools,
    CallTool,
    Smoke,
    LookupSmoke,
    Register,
    LookupRegistration,
    Validate,
    Publish,
    Status,
}

#[derive(Clone, Copy, Debug)]
pub enum Fault {
    Denied,
    Unavailable,
    Timeout,
    Malformed,
    /// Commit the operation but simulate a lost response at the gateway.
    LostReply,
}

#[derive(Default)]
struct World {
    now_ms: u64,
    attempts: HashMap<Operation, u64>,
    faults: HashMap<Operation, VecDeque<Fault>>,
    tasks: Vec<agent::Task>,
    task_prefix: String,
    registrations: Vec<management::Registration>,
    smoke: HashMap<String, contracts::rollout::SmokeReceipt>,
    runtime_card: Option<Value>,
    pages: catalog::Pages,
    changed_schema: bool,
    read_revoked: bool,
    text_only: bool,
    no_delegation: bool,
    request_merge: bool,
    upstream_reads: u64,
}

#[derive(Clone, Default)]
pub struct Fixture(Arc<Mutex<World>>);

type Reply = Result<Value, StatusCode>;

impl Fixture {
    /// A replacement in-memory gateway must never recycle IDs against a
    /// persistent runtime. Unit fixtures retain their deterministic sequence.
    pub fn isolated(instance: [u8; 16]) -> Self {
        Self(Arc::new(Mutex::new(World {
            task_prefix: format!("{}-", hex::encode(instance)),
            ..World::default()
        })))
    }

    pub fn agent(&self) -> Router {
        agent::routes().with_state(self.clone())
    }

    pub fn llm(&self) -> Router {
        inference::llm().with_state(self.clone())
    }

    pub fn mcp(&self) -> Router {
        inference::mcp().with_state(self.clone())
    }

    pub fn management(&self) -> Router {
        management::routes().with_state(self.clone())
    }

    pub fn advance_ms(&self, delta: u64) {
        let mut world = self.0.lock().unwrap();
        world.now_ms = world
            .now_ms
            .checked_add(delta)
            .expect("fixture time overflow");
    }

    pub fn now_ms(&self) -> u64 {
        self.0.lock().unwrap().now_ms
    }

    pub fn attempts(&self, op: Operation) -> u64 {
        self.0
            .lock()
            .unwrap()
            .attempts
            .get(&op)
            .copied()
            .unwrap_or(0)
    }

    pub fn upstream_reads(&self) -> u64 {
        self.0.lock().unwrap().upstream_reads
    }

    pub fn inject(&self, op: Operation, fault: Fault) {
        self.0
            .lock()
            .unwrap()
            .faults
            .entry(op)
            .or_default()
            .push_back(fault);
    }

    pub fn revoke_read(&self) {
        let mut world = self.0.lock().unwrap();
        world.read_revoked = true;
        world.pages.invalidate();
    }

    pub fn disable_tool_calling(&self) {
        let mut world = self.0.lock().unwrap();
        world.text_only = true;
        world.pages.invalidate();
    }

    pub fn disable_delegation(&self) {
        self.0.lock().unwrap().no_delegation = true;
    }

    pub fn request_merge(&self) {
        self.0.lock().unwrap().request_merge = true;
    }

    fn respond(&self, op: Operation, run: impl FnOnce(&mut World) -> Reply) -> Response {
        let mut world = self.0.lock().unwrap();
        *world.attempts.entry(op).or_default() += 1;
        let fault = world.faults.get_mut(&op).and_then(VecDeque::pop_front);
        let response = match fault {
            Some(Fault::Denied) => StatusCode::FORBIDDEN.into_response(),
            Some(Fault::Unavailable) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            Some(Fault::Timeout) => StatusCode::GATEWAY_TIMEOUT.into_response(),
            Some(Fault::Malformed) => ([("content-type", "application/json")], "{").into_response(),
            Some(Fault::LostReply) => match run(&mut world) {
                Ok(_) => StatusCode::GATEWAY_TIMEOUT.into_response(),
                Err(status) => status.into_response(),
            },
            None => run(&mut world).map(Json).into_response(),
        };
        ([("x-fixture-revision", REVISION)], response).into_response()
    }
}

fn actor(headers: &HeaderMap) -> Result<&str, StatusCode> {
    match headers.get("x-fixture-actor").and_then(|v| v.to_str().ok()) {
        Some(user @ ("alice" | "bob")) => Ok(user),
        _ => Err(StatusCode::FORBIDDEN),
    }
}

fn key(headers: &HeaderMap) -> Result<&str, StatusCode> {
    headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.trim().is_empty())
        .ok_or(StatusCode::BAD_REQUEST)
}
