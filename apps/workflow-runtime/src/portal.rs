//! Isolated Agent Gateway for one named Portal user. Only the signed task
//! protocol crosses into the runtime. No browser can supply a route or pin.
use super::*;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode},
    middleware::{Next, from_fn},
    response::Response,
    routing::{get, post},
};
use contracts::{
    TaskStatus,
    rollout::{WORKFLOW, workflow_card},
};
use gateway::Sandbox;
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use serde::Deserialize;
use std::{
    net::SocketAddr,
    time::{SystemTime, UNIX_EPOCH},
};

type Http<T> = Result<T, StatusCode>;
type Worker = Runtime<Sandbox>;
const DENIED: StatusCode = StatusCode::FORBIDDEN;
const BAD: StatusCode = StatusCode::BAD_REQUEST;

/// Matches the Portal server's fixture settings. This isolated gateway
/// supports exactly one subject and the full task contract.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub address: SocketAddr,
    grants: [Grant; 1],
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Grant {
    tenant: String,
    project: String,
    subject: Uuid,
    token: String,
    expires_at: i64,
    submit: bool,
    manage: bool,
}

impl Settings {
    pub fn router(self, worker: Arc<Worker>) -> Result<Router, Error> {
        let [g] = self.grants;
        if !self.address.ip().is_loopback()
            || self.address.port() == 0
            || Some(self.address) == worker.published
            || g.tenant != worker.id.scope.tenant
            || g.project != worker.id.scope.project
            || !g.submit
            || !g.manage
        {
            return Err(Error::Forbidden);
        }
        worker.portal_fixture(g.subject, g.token, g.expires_at)
    }
}

struct Gateway {
    worker: Arc<Worker>,
    subject: String,
    token: String,
    expiry: i64,
    signer: [u8; 32],
}

impl Worker {
    /// Use a separate queue from editor previews, even when sharing a DB.
    pub fn published(mut self, address: SocketAddr) -> Result<Self, Error> {
        if !address.ip().is_loopback() || address.port() == 0 {
            return Err(Error::Forbidden);
        }
        self.published = Some(address);
        Ok(self)
    }

    pub fn portal_fixture(
        self: Arc<Self>,
        subject: Uuid,
        token: String,
        expiry: i64,
    ) -> Result<Router, Error> {
        self.target()?;
        if subject.is_nil()
            || !(32..=256).contains(&token.len())
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        {
            return Err(Error::InvalidKey);
        }
        let mut signer = [0; 32];
        SystemRandom::new()
            .fill(&mut signer)
            .map_err(|_| Error::SourceUnavailable)?;
        let gateway = Gateway {
            worker: self,
            subject: subject.to_string(),
            token: format!("Bearer {token}"),
            expiry,
            signer,
        };
        Ok(Router::new()
            .route("/api/v1/agents", get(list))
            .route("/api/v1/tasks", post(submit))
            .route("/api/v1/tasks/{id}", get(lookup))
            .route("/api/v1/tasks/{id}/cancel", post(cancel))
            .layer(DefaultBodyLimit::max(32 * 1024))
            .layer(from_fn(
                |req: axum::extract::Request, next: Next| async move {
                    let mut res: Response = next.run(req).await;
                    res.headers_mut()
                        .insert("x-fixture-revision", "agent-tasks-v1".parse().unwrap());
                    res.headers_mut()
                        .insert("cache-control", "no-store".parse().unwrap());
                    res
                },
            ))
            .with_state(Arc::new(gateway)))
    }
}

fn single<'a>(h: &'a HeaderMap, key: &str) -> Http<&'a str> {
    let mut values = h.get_all(key).iter();
    let value = values.next().and_then(|v| v.to_str().ok()).ok_or(BAD)?;
    if values.next().is_some() {
        return Err(BAD);
    }
    Ok(value)
}

fn operation(h: &HeaderMap) -> Http<&str> {
    let key = single(h, "idempotency-key")?;
    if !(1..=128).contains(&key.len())
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    {
        return Err(BAD);
    }
    Ok(key)
}

fn status(e: Error) -> StatusCode {
    match e {
        Error::NotFound => StatusCode::NOT_FOUND,
        Error::Forbidden | Error::CorruptVersion => DENIED,
        Error::Conflict => StatusCode::CONFLICT,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

enum Form {
    Guide,
    PullRequest,
    Structured,
}
impl Form {
    fn of(snapshot: &Snapshot) -> Http<Self> {
        let graph = snapshot.graph();
        let Some(workflow::Node::Input { fields, .. }) = graph.nodes.get(&graph.entry) else {
            return Err(DENIED);
        };
        Ok(if fields.len() == 1 && fields.contains_key("brief") {
            Self::Guide
        } else if fields.len() == 2
            && fields.contains_key("repository")
            && fields.contains_key("number")
        {
            Self::PullRequest
        } else {
            Self::Structured
        })
    }
    fn description(&self) -> &'static str {
        match self {
            Self::Guide => "輸入復原指南的需求，工作流會撰寫、審查並修訂草稿。",
            Self::PullRequest => "輸入 demo/review 的 PR 編號，例如 123，取得審查報告。",
            Self::Structured => "請依已發佈的輸入格式提交 JSON 物件。",
        }
    }
    fn input(&self, text: &str) -> Http<String> {
        Ok(match self {
            Self::Guide => json!({"brief":text}).to_string(),
            Self::PullRequest => {
                let number = text.parse::<u32>().map_err(|_| BAD)?;
                if number.to_string() != text {
                    return Err(BAD);
                }
                json!({"repository":"demo/review","number":number}).to_string()
            }
            Self::Structured => text.to_owned(),
        })
    }
}

impl Gateway {
    fn authorize(&self, h: &HeaderMap) -> Http<i64> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| DENIED)?
            .as_secs() as i64;
        if self.expiry <= now
            || single(h, "authorization").ok() != Some(&self.token)
            || h.contains_key("cookie")
            || h.contains_key("x-csrf-token")
        {
            return Err(DENIED);
        }
        Ok(self.expiry.min(now + 300))
    }
    async fn resolve(&self, task: Option<&str>) -> Result<(ReleasePin, Snapshot), Error> {
        let mut db = self.worker.begin().await?;
        let prior = if let Some(task) = task {
            db.portal_task(&self.subject, task).await?
        } else {
            None
        };
        let pin = match prior {
            Some((_, pin)) => pin,
            None => {
                db.route(&self.subject, None, &self.worker.target()?)
                    .await?
            }
        };
        let (snapshot, _, _) = self
            .worker
            .restore_bound(&mut db, pin.version_id, &self.subject, true, Some(&pin))
            .await?;
        db.commit().await?;
        Ok((pin, snapshot))
    }

    async fn call(
        &self,
        task: &str,
        pin: ReleasePin,
        expiry: i64,
        method: &str,
        mut params: Value,
    ) -> Http<Json<Value>> {
        params["metadata"] = json!({"caller":"agent-gateway","audience":"workflow-runtime",
            "tenant":"demo","project":"review","environment":pr::TARGET_ENV,"deployment":pin.job_id,
            "release":pin,"subject":self.subject,"versionId":pin.version_id,"platformTaskId":task,"expiresAt":expiry});
        let listener = a2a::published_workflow_fixture(
            pin,
            self.signer,
            ingress::Private(self.worker.clone()),
        );
        let (run, result) =
            studio::signed_rpc(listener, &self.signer, "/a2a/workflow", method, params)
                .await
                .map_err(status)?;
        let (state, version, answer) = match result {
            TaskStatus::Submitted => ("submitted", 1, None),
            TaskStatus::CancelRequested | TaskStatus::Unknown => {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            TaskStatus::Working => ("working", 2, None),
            TaskStatus::Failed | TaskStatus::ReviewRequired => ("failed", 3, None),
            TaskStatus::Cancelled => ("canceled", 3, None),
            TaskStatus::Completed(text) => {
                let value: Value = serde_json::from_str(&text).map_err(|_| DENIED)?;
                let answer = value
                    .get("draft")
                    .or_else(|| value.get("report"))
                    .and_then(Value::as_str)
                    .unwrap_or(&text);
                if answer.len() > 4096 || answer.trim().is_empty() {
                    return Err(DENIED);
                }
                ("completed", 3, Some(answer.to_owned()))
            }
        };
        Ok(Json(
            json!({"schema_version":1,"org_id":"demo","project_id":"review","agent_id":WORKFLOW,
            "task_id":task,"upstream_id":run,"state":state,"version":version,"answer":answer}),
        ))
    }
    async fn control(&self, h: HeaderMap, id: String, method: &str) -> Http<Json<Value>> {
        let expiry = self.authorize(&h)?;
        let mut db = self.worker.begin().await.map_err(status)?;
        let (run, pin) = db
            .portal_task(&self.subject, &id)
            .await
            .map_err(status)?
            .ok_or(StatusCode::NOT_FOUND)?;
        db.commit().await.map_err(status)?;
        self.call(&id, pin, expiry, method, json!({"id":run})).await
    }
}

async fn list(State(g): State<Arc<Gateway>>, h: HeaderMap) -> Http<Json<Value>> {
    g.authorize(&h)?;
    let (pin, snapshot) = g.resolve(None).await.map_err(status)?;
    let mut card = workflow_card(g.worker.target().map_err(status)?.address, pin.version_id);
    card["displayName"] = json!("工作流助理");
    card["description"] = json!(Form::of(&snapshot)?.description());
    Ok(Json(json!({"data":[card]})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Submit {
    agent_id: String,
    input: Message,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Message {
    message_id: String,
    role: String,
    parts: [Part; 1],
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Part {
    text: String,
}

async fn submit(
    State(g): State<Arc<Gateway>>,
    h: HeaderMap,
    Json(body): Json<Submit>,
) -> Http<(StatusCode, Json<Value>)> {
    let expiry = g.authorize(&h)?;
    let key = operation(&h)?;
    let text = &body.input.parts[0].text;
    if body.agent_id != WORKFLOW
        || body.input.message_id != key
        || body.input.role != "ROLE_USER"
        || text.len() > 4096
        || text.trim().is_empty()
        || text.contains('\0')
    {
        return Err(BAD);
    }
    // Stable across retries and process restarts. The ID conveys no authority.
    let identity = json!(["demo", "review", WORKFLOW, g.subject, key]).to_string();
    let hash = digest::digest(&digest::SHA256, identity.as_bytes());
    let task = hex::encode(hash.as_ref());
    let (pin, snapshot) = g.resolve(Some(&task)).await.map_err(status)?;
    let input = Form::of(&snapshot)?.input(text)?;
    snapshot
        .result(&snapshot.graph().entry, input.as_bytes())
        .map_err(|_| BAD)?;
    let params = json!({"message":{"messageId":key,"role":"ROLE_USER","parts":[{"text":input}]}});
    let task = g.call(&task, pin, expiry, "SendMessage", params).await?;
    Ok((StatusCode::ACCEPTED, task))
}

async fn lookup(
    State(g): State<Arc<Gateway>>,
    Path(id): Path<String>,
    h: HeaderMap,
) -> Http<Json<Value>> {
    g.control(h, id, "GetTask").await
}
async fn cancel(
    State(g): State<Arc<Gateway>>,
    Path(id): Path<String>,
    h: HeaderMap,
    Json(value): Json<Value>,
) -> Http<Json<Value>> {
    operation(&h)?;
    if value != json!({}) {
        return Err(BAD);
    }
    g.control(h, id, "CancelTask").await
}
