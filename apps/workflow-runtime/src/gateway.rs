//! Offline contracts for the private gateway doubles. No provider, tool server,
//! arbitrary destination, credential or network client belongs in this worker.
use contracts::Uuid;
use serde_json::{Value, json};
pub use workflow::fixture::Authority;

#[derive(Clone, Debug, PartialEq)]
pub enum Call {
    Specialist {
        version: Uuid,
    },
    Model {
        alias: String,
        instructions: String,
        fields: Value,
        max_output_tokens: u32,
    },
    Summary {
        alias: String,
        max_output_tokens: u32,
        max_bytes: usize,
    },
    Write {
        target: String,
        schema: String,
        digest: String,
    },
    Read {
        target: String,
        schema: String,
        max_bytes: usize,
    },
}

#[derive(Clone, Debug)]
pub struct Request {
    pub branch: Option<String>,
    pub release: Option<(contracts::rollout::ReleasePin, std::net::SocketAddr)>,
    pub scenario: String,
    pub ordinal: i32,
    pub subject: String,
    pub task: String,
    pub child_task: Option<Uuid>,
    pub expires_at: i64,
    pub run: Uuid,
    pub version: Uuid,
    pub visit: Uuid,
    pub operation: Uuid,
    pub attempt: Uuid,
    pub node: String,
    pub iteration: i32,
    pub input: Value,
    pub context: Value,
    pub call: Call,
    pub token_limit: i32,
    pub cost_limit: i64,
}

pub enum Reply {
    Result {
        bytes: Vec<u8>,
        receipt: Uuid,
        tokens: i32,
        cost: i64,
    },
    /// Authoritative timeout before acceptance. Never infer this from a lost reply.
    NotStarted,
    Denied,
    Unavailable,
    Unknown,
}

pub trait Gateways: Send + Sync + 'static {
    fn authority(&self) -> Authority;
    fn dispatch(&self, request: Request) -> impl Future<Output = Reply> + Send;
    fn cancel(&self, operation: Uuid);
    fn alarm(&self) {
        eprintln!("workflow evidence unavailable")
    }
}

/// Isolated, deterministic PR and guide fixtures for the opt-in image.
/// Unsupported operations stop here. Only the fixture gateway owns answers.
#[derive(Default)]
pub struct Sandbox(Option<sqlx::PgPool>);

impl Sandbox {
    pub fn new(pool: sqlx::PgPool) -> Self {
        Self(Some(pool))
    }

    async fn record(&self, r: &Request, digest: &str) -> Result<bool, storage::Error> {
        let Some(pool) = &self.0 else {
            return Ok(false);
        };
        let id = storage::Identity {
            scope: contracts::pr::fixture_catalog().scope,
            actor: "workflow-runtime".into(),
        };
        let mut db = storage::workflows::Store::begin(pool, &id).await?;
        let run = db
            .lock(Some(r.run))
            .await?
            .ok_or(storage::Error::NotFound)?;
        let version = db.version(run.version_id).await?;
        if run.subject != r.subject
            || run.task_id != r.task
            || run.visit_id != r.visit
            || run.version_id != r.version
            || run.operation_id != r.operation
            || db.grant(&r.subject, "sandbox").await? != Some(version.connection_id)
            || db.workflow_skills(r.version, true).await.is_err()
        {
            return Ok(false);
        }
        let Some(draft) = r.input["draft"].as_str() else {
            return Ok(false);
        };
        if r.input != json!({"draft":draft}) {
            return Ok(false);
        }
        db.record_guide(&run, r.attempt, draft, digest).await
    }
}
impl Gateways for Sandbox {
    fn authority(&self) -> Authority {
        Authority::fixture()
    }
    fn cancel(&self, _: Uuid) {} // All three doubles complete synchronously.
    async fn dispatch(&self, r: Request) -> Reply {
        if r.task.is_empty() {
            return Reply::Denied;
        }
        if let Some((pin, addr)) = &r.release {
            if pin.version_id != r.version
                || !addr.ip().is_loopback()
                || addr.port() == 0
                || r.subject.parse::<Uuid>().is_err()
                || matches!(r.call, Call::Write { .. })
            {
                return Reply::Denied;
            }
        } else if !matches!(r.subject.as_str(), "alice" | "author") {
            return Reply::Denied;
        }
        if matches!(r.call, Call::Specialist { .. }) {
            return match &self.0 {
                Some(pool) => super::specialist::dispatch(pool, r).await,
                None => Reply::Denied,
            };
        }
        let scores: &[i32] = match r.scenario.as_str() {
            "denied" if matches!(r.call, Call::Read { .. }) => return Reply::Denied,
            "retry" if matches!(r.call, Call::Read { .. }) && r.ordinal == 1 => {
                return Reply::NotStarted;
            }
            "invalid" if matches!(r.call, Call::Model { .. }) => {
                return Reply::Result {
                    bytes: b"{}".to_vec(),
                    receipt: r.attempt,
                    tokens: 1,
                    cost: 1,
                };
            }
            "alternating" => &[40, 61, 45, 70, 75],
            "stalled" => &[65, 65, 64, 65],
            "pass" => &[95],
            _ => &[65, 82, 95],
        };
        let (value, tokens) = match &r.call {
            Call::Write {
                target,
                schema,
                digest,
            } if target == workflow::fixture::WRITE_TARGET
                && schema == workflow::fixture::WRITE_SCHEMA
                && r.scenario != "write-denied" =>
            {
                match self.record(&r, digest).await {
                    Ok(false) => return Reply::Denied,
                    Ok(true) if r.scenario != "write-unknown" => (json!({"status":"recorded"}), 0),
                    _ => return Reply::Unknown,
                }
            }
            Call::Read { target, schema, .. }
                if target == "fixture-pr-read"
                    && schema
                        == "sha256:5c719e13950aeb0277a31677935c7158d6f964a7ed10c79e29ac51938ed26d08" =>
            {
                (
                    json!({"text":if r.input["number"]==123 {"retry change"}else{"docs"}}),
                    0,
                )
            }
            Call::Summary { alias, .. } if alias == "review-fast" => {
                (json!("Review the recovery steps."), 12)
            }
            Call::Model { alias, fields, .. } if alias == "review-fast" => (
                match r.branch.as_deref().unwrap_or(&r.node) {
                    "risk" => {
                        json!({"level":if r.input["diff"]=="retry change" {"high"}else{"low"},"report":"Synthetic PR report"})
                    }
                    "research" => json!({"notes":"Check the previous deployment."}),
                    "writer" => json!({"draft":format!("Recovery guide {}",r.iteration)}),
                    "review" if fields.get("decision").is_some() => {
                        let score = scores.get(r.iteration as usize - 1).copied().unwrap_or(95);
                        let decision = match r.scenario.as_str() {
                            "ai-escalate" => "escalate",
                            "ai-conflict" => "approve",
                            "ai-unauthorized" => "publish",
                            _ if score < 60 => "research",
                            _ if score < 90 => "revise",
                            _ => "approve",
                        };
                        let mut answer = json!({"score":score,"decision":decision,"reason":"Synthetic recovery assessment.","feedback":"Verify rollback."});
                        if r.scenario == "ai-forged" {
                            answer["next"] = json!("approval");
                        }
                        answer
                    }
                    "verify" => {
                        json!({"score":if r.iteration==1 && r.scenario!="pass" {65}else{95},"feedback":"Check the release notes."})
                    }
                    "review" => {
                        json!({"score":scores.get(r.iteration as usize-1).copied().unwrap_or(95),"feedback":"Verify rollback."})
                    }
                    _ => return Reply::Denied,
                },
                32,
            ),
            _ => return Reply::Denied,
        };
        Reply::Result {
            bytes: value.to_string().into_bytes(),
            receipt: r.attempt,
            tokens,
            cost: i64::from(tokens.max(1)),
        }
    }
}
