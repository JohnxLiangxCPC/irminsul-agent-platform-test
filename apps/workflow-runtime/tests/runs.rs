//! Signed Agent Gateway fixture and isolated, deterministic LLM/MCP doubles.
//! The owner connection only provisions grants, injects faults and inspects
//! durable state. Every task action uses the private listener.
use axum::{
    Router,
    body::{Body, to_bytes},
    http::Request as Http,
};
use contracts::Uuid;
use ring::hmac;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Notify;
use tower::ServiceExt;
use workflow_runtime::{Runtime, gateway::*};

const GUIDE: &[u8] = include_bytes!("../../../spec/fixtures/workflows/revise-guide.json");
const PR: &[u8] = include_bytes!("../../../spec/fixtures/workflows/pr-risk.json");
const KEY: [u8; 32] = [41; 32];
fn guide() -> Value {
    json!({"brief":"synthetic-private-input"})
}
fn pr(number: i32) -> Value {
    json!({"repository":"demo/review","number":number})
}
fn change(source: &[u8], edit: impl FnOnce(&mut Value)) -> Vec<u8> {
    let mut g: Value = serde_json::from_slice(source).unwrap();
    edit(&mut g["spec"]);
    g.to_string().into_bytes()
}

#[derive(Default)]
struct Double {
    reviews: std::sync::OnceLock<PgPool>,
    calls: Mutex<Vec<Request>>,
    faults: Mutex<VecDeque<Reply>>,
    scores: Mutex<VecDeque<i32>>,
    alarms: AtomicUsize,
    cancellations: Mutex<Vec<Uuid>>,
    revoked: AtomicBool,
    drift: AtomicBool,
    paused_branches: Mutex<Vec<String>>,
    pause: AtomicBool,
    entered: Notify,
    resume: Notify,
}

impl Double {
    fn calls(&self) -> Vec<Request> {
        self.calls.lock().unwrap().clone()
    }
    fn inject(&self, r: Reply) {
        self.faults.lock().unwrap().push_back(r)
    }
    fn names(&self) -> Vec<String> {
        self.calls().into_iter().map(|r| r.node).collect()
    }
}
impl Gateways for Double {
    fn authority(&self) -> Authority {
        let mut a = Authority::fixture();
        if self.revoked.load(SeqCst) {
            a.catalog.tools.clear()
        }
        if self.drift.load(SeqCst) {
            a.policy.version = "changed".into()
        }
        a
    }
    fn cancel(&self, id: Uuid) {
        self.cancellations.lock().unwrap().push(id)
    }
    fn alarm(&self) {
        self.alarms.fetch_add(1, SeqCst);
    }
    async fn dispatch(&self, r: Request) -> Reply {
        assert!(r.cost_limit > 0);
        self.calls.lock().unwrap().push(r.clone());
        if self.pause.swap(false, SeqCst)
            || r.branch
                .as_ref()
                .is_some_and(|b| self.paused_branches.lock().unwrap().contains(b))
        {
            self.entered.notify_one();
            self.resume.notified().await;
        }
        if let Some(f) = self.faults.lock().unwrap().pop_front() {
            return f;
        }
        if let Some(pool) = self.reviews.get() {
            return retrieval::dispatch(pool, r).await;
        }
        if r.node == "review" || r.node == "verify" {
            let score = self
                .scores
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected review");
            return Reply::Result {
                bytes: json!({"score":score,"feedback":format!("private-feedback-{score}")})
                    .to_string()
                    .into_bytes(),
                receipt: r.attempt,
                tokens: 9,
                cost: 9,
            };
        }
        Sandbox::default().dispatch(r).await
    }
}

struct Case {
    owner: PgPool,
    pool: PgPool,
    worker: Arc<Runtime<Double>>,
    gateway: Arc<Double>,
    agent: Router,
    version: Uuid,
}

impl Case {
    async fn new(owner: &PgPool, source: &[u8], scores: &[i32]) -> Self {
        sqlx::raw_sql("INSERT INTO irminsul.project_roles VALUES('demo','review','alice','author'),
            ('demo','review','workflow-runtime','workflow') ON CONFLICT DO NOTHING;
            INSERT INTO irminsul.connections(tenant_id,project_id,slug,secret_ref)
            VALUES ('demo','review','sandbox','secret://fixture') ON CONFLICT DO NOTHING;
            INSERT INTO irminsul.connection_grants
            SELECT 'demo','review','alice',id FROM irminsul.connections WHERE slug='sandbox' ON CONFLICT DO NOTHING;")
            .execute(owner).await.unwrap();
        let pool = PgPool::connect_with(
            owner
                .connect_options()
                .as_ref()
                .clone()
                .username("irminsul_workflow")
                .password(&std::env::var("IRMINSUL_WORKFLOW_PASSWORD").unwrap()),
        )
        .await
        .unwrap();
        let gateway = Arc::new(Double::default());
        gateway.scores.lock().unwrap().extend(scores);
        let worker = Arc::new(Runtime::new(pool.clone(), gateway.clone()).await.unwrap());
        let version = worker.worker;
        worker.register(version, source).await.unwrap();
        let agent = worker.clone().private(version, KEY).await.unwrap();
        Self {
            owner: owner.clone(),
            pool,
            worker,
            gateway,
            agent,
            version,
        }
    }
    async fn restart(&self) -> Arc<Runtime<Double>> {
        Arc::new(
            Runtime::new(self.pool.clone(), self.gateway.clone())
                .await
                .unwrap(),
        )
    }
    async fn signed(&self, body: Value, key: &[u8]) -> (u16, Value) {
        let data = body.to_string();
        let signed = format!("POST /a2a/workflow\nA2A-Version: 1.0\n{data}");
        let key = hmac::Key::new(hmac::HMAC_SHA256, key);
        let mac = hex::encode(hmac::sign(&key, signed.as_bytes()).as_ref());
        let request = Http::post("/a2a/workflow")
            .header("authorization", format!("Fixture-HMAC {mac}"))
            .header("a2a-version", "1.0")
            .header("content-type", "application/json")
            .body(Body::from(data))
            .unwrap();
        let response = self.agent.clone().oneshot(request).await.unwrap();
        let code = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), 131072).await.unwrap();
        (code, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }
    fn rpc(&self, method: &str, data: Value) -> Value {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut params = if method == "SendMessage" {
            json!({"message":{"messageId":self.version,"role":"ROLE_USER","parts":[{"text":data.to_string()}]}})
        } else {
            json!({"id":data})
        };
        params["metadata"] = json!({"caller":"agent-gateway","audience":"workflow-runtime",
            "tenant":"demo","project":"review","environment":"sandbox","deployment":"workflow-private",
            "subject":"alice","versionId":self.version,"platformTaskId":self.version,"expiresAt":now+240});
        json!({"jsonrpc":"2.0","id":"gateway","method":method,"params":params})
    }
    async fn rpc_ok(&self, method: &str, data: Value) -> Value {
        let (code, r) = self.signed(self.rpc(method, data), &KEY).await;
        assert_eq!(code, 200);
        r["result"].clone()
    }
    async fn start(&self, input: Value) -> Uuid {
        serde_json::from_value(self.rpc_ok("SendMessage", input).await["task"]["id"].clone())
            .unwrap()
    }
    async fn step(&self) {
        assert!(self.worker.tick().await.unwrap())
    }
    async fn drain(&self, id: Uuid) -> String {
        for _ in 0..110 {
            if !self.worker.tick().await.unwrap() {
                return self.state(id).await;
            }
        }
        panic!("unbounded execution")
    }
    async fn state(&self, id: Uuid) -> String {
        sqlx::query_scalar("SELECT state FROM irminsul.workflow_runs WHERE run_id=$1")
            .bind(id)
            .fetch_one(&self.owner)
            .await
            .unwrap()
    }
    async fn last(&self, id: Uuid) -> String {
        sqlx::query_scalar("SELECT reason FROM irminsul.workflow_transitions WHERE run_id=$1 ORDER BY revision DESC LIMIT 1")
            .bind(id).fetch_one(&self.owner).await.unwrap()
    }
    async fn active(&self, id: Uuid) -> (String, i32) {
        sqlx::query_as(
            "SELECT node,iteration FROM irminsul.workflow_runs JOIN irminsul.workflow_steps
            USING(tenant_id,project_id,run_id,visit_id) WHERE run_id=$1",
        )
        .bind(id)
        .fetch_one(&self.owner)
        .await
        .unwrap()
    }
    async fn spawn(&self) -> tokio::task::JoinHandle<Result<bool, storage::Error>> {
        self.gateway.pause.store(true, SeqCst);
        let w = self.worker.clone();
        let t = tokio::spawn(async move { w.tick().await });
        tokio::time::timeout(Duration::from_secs(5), self.gateway.entered.notified())
            .await
            .unwrap();
        t
    }
    async fn expire(&self, id: Uuid) {
        sqlx::query(
            "UPDATE irminsul.workflow_runs SET due=now()-interval '1 second' WHERE run_id=$1",
        )
        .bind(id)
        .execute(&self.owner)
        .await
        .unwrap();
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn private_pr_branches_and_signed_control(owner: PgPool) {
    for (n, status, steps) in [(123, "manual review required", 5), (124, "reviewed", 6)] {
        let c = Case::new(&owner, PR, &[]).await;
        let req = c.rpc("SendMessage", pr(n));
        assert_eq!(c.signed(req.clone(), &[11; 32]).await.0, 401);
        for (k, v) in [
            ("audience", "agent-runtime"),
            ("deployment", "review-private"),
            ("project", "elsewhere"),
            ("subject", "bob"),
        ] {
            let mut bad = req.clone();
            bad["params"]["metadata"][k] = json!(v);
            assert_eq!(c.signed(bad, &KEY).await.0, 403);
        }
        assert_eq!(
            c.signed(c.rpc("SendMessage", json!({"number":n})), &KEY)
                .await
                .0,
            400
        );
        let id = c.start(pr(n)).await;
        assert_eq!(c.start(pr(n)).await, id);
        assert_eq!(c.signed(c.rpc("SendMessage", pr(n + 1)), &KEY).await.0, 409);
        assert_eq!(c.drain(id).await, "succeeded");
        let reply = c.rpc_ok("GetTask", json!(id)).await;
        assert_eq!(reply["status"]["state"], "TASK_STATE_COMPLETED");
        let out: Value =
            serde_json::from_str(reply["artifacts"][0]["parts"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(out["status"], status);
        assert_eq!(c.gateway.names(), ["read", "risk"]);
        let row: (i32, i32, i64) = sqlx::query_as(
            "SELECT attempts,tokens,cost FROM irminsul.workflow_runs WHERE run_id=$1",
        )
        .bind(id)
        .fetch_one(&owner)
        .await
        .unwrap();
        assert_eq!(row, (steps, 32, 33));
    }
}

#[path = "runs/loops.rs"]
mod loops;

#[path = "runs/nested.rs"]
mod nested;
#[path = "runs/parallel.rs"]
mod parallel;

#[path = "runs/ai.rs"]
mod ai;
#[path = "runs/limits.rs"]
mod limits;
#[path = "runs/recovery.rs"]
mod recovery;
#[path = "runs/retrieval.rs"]
mod retrieval;
