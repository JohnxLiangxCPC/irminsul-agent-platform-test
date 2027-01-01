//! Real publisher and PostgreSQL with the isolated target gateway.
use super::*;
const USER: &str = "00000000-0000-4000-8000-000000000069";
const TASKS: &str = "/api/v1/tasks";
const AGENTS: &str = "/api/v1/agents";

async fn member(owner: &PgPool) {
    sqlx::query("INSERT INTO irminsul.portal_subjects VALUES ($1::text::uuid,'https://idp.test','user-portal')")
        .bind(USER).execute(owner).await.unwrap();
    sqlx::query("INSERT INTO irminsul.portal_memberships VALUES ('demo','review',$1::text::uuid,'portal','入口使用者',NULL,true)")
        .bind(USER).execute(owner).await.unwrap();
    sqlx::query("INSERT INTO irminsul.project_roles VALUES ('demo','review',$1,'workflow_user')")
        .bind(USER)
        .execute(owner)
        .await
        .unwrap();
    sqlx::query("INSERT INTO irminsul.connection_grants VALUES ('demo','review',$1,'00000000-0000-0000-0000-000000000003')")
        .bind(USER).execute(owner).await.unwrap();
}

fn token() -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0; 32];
    SystemRandom::new().fill(&mut bytes).unwrap();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl Lab {
    async fn target_worker(&self) -> Arc<Runtime<Sandbox>> {
        let pool = self.worker_pool.clone();
        Arc::new(
            Runtime::new(pool.clone(), Arc::new(Sandbox::new(pool)))
                .await
                .unwrap()
                .published(target().address)
                .unwrap(),
        )
    }
    async fn activate(&self, v: Uuid, job: Uuid, n: i64) -> Value {
        self.card(v);
        assert_eq!(self.run(job).await.unwrap(), "pending");
        self.ack(&format!("target-{n}"));
        assert_eq!(self.run(job).await.unwrap(), "completed");
        let pin = self.verify(job).await.unwrap()["pin"].clone();
        assert_eq!(pin["revision"], n);
        assert_eq!(pin["versionId"], json!(v));
        assert_eq!(pin["jobId"], json!(job));
        pin
    }
    async fn publish(&self, doc: &str, n: i64) -> Value {
        let version = self.freeze(doc, n).await;
        self.test(version, 10 * n as u128, doc == PR).await;
        let job = self.queue(version, n as u128).await;
        self.activate(version, job, n).await
    }
    async fn rollback(&self, first: &Value, second: &Value) -> Value {
        let version = first["versionId"].as_str().unwrap();
        let source = first["jobId"].as_str().unwrap();
        let review = invoke(
            &self.app,
            BIND,
            &["review-workflow-rollback-fixture", version, source],
            &self.management,
        )
        .await
        .unwrap();
        assert_eq!(review["manifest"]["action"], "rollback_workflow_fixture");
        assert_eq!(review["manifest"]["rollbackOf"], *first);
        assert_eq!(review["manifest"]["baseline"], *second);
        let digest = review["reviewDigest"].as_str().unwrap();
        let when = expiry().to_string();
        let k = key(3).to_string();
        let args = [
            "approve-workflow-rollback-fixture",
            version,
            source,
            digest,
            &when,
            &k,
        ];
        for (i, wrong) in [
            (2, second["jobId"].as_str().unwrap()),
            (3, "unreviewed"),
            (4, "1"),
        ] {
            let mut bad = args;
            bad[i] = wrong;
            assert!(
                invoke(&self.app, BIND, &bad, &self.management)
                    .await
                    .is_err()
            );
        }
        let queued = invoke(&self.app, BIND, &args, &self.management)
            .await
            .unwrap();
        assert_eq!(
            invoke(&self.app, BIND, &args, &self.management)
                .await
                .unwrap(),
            queued
        );
        assert!(
            invoke(
                &self.app,
                BIND,
                &["approve-workflow-fixture", version, digest, &when, &k],
                &self.management
            )
            .await
            .is_err()
        );
        let job = queued["jobId"].as_str().unwrap().parse().unwrap();
        let pin = self.activate(version.parse().unwrap(), job, 3).await;
        assert_eq!(pin["digest"], first["digest"]);
        assert_ne!(pin["registrationId"], first["registrationId"]);
        assert!(self.verify(source.parse().unwrap()).await.is_err());
        pin
    }
}

struct Client {
    router: Router,
    token: String,
}
impl Client {
    fn new(worker: &Arc<Runtime<Sandbox>>, user: &str) -> Self {
        let token = token();
        let router = worker
            .clone()
            .portal_fixture(user.parse().unwrap(), token.clone(), expiry())
            .unwrap();
        Self { router, token }
    }
    async fn request(&self, path: &str, body: Option<(&str, Value)>, code: u16) -> Value {
        let mut req = HttpRequest::builder()
            .uri(path)
            .header("authorization", format!("Bearer {}", self.token));
        let body = if let Some((key, body)) = body {
            req = req
                .method("POST")
                .header("idempotency-key", key)
                .header("content-type", "application/json");
            Body::from(body.to_string())
        } else {
            Body::empty()
        };
        let res = self
            .router
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status().as_u16(), code, "{path}");
        assert_eq!(res.headers()["x-fixture-revision"], "agent-tasks-v1");
        let data = to_bytes(res.into_body(), 65536).await.unwrap();
        if data.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&data).unwrap()
        }
    }
    async fn submit(&self, key: &str, text: &str, code: u16) -> Value {
        self.request(
            TASKS,
            Some((
                key,
                json!({"agent_id":"workflow-assistant","input":{
            "messageId":key,"role":"ROLE_USER","parts":[{"text":text}]}}),
            )),
            code,
        )
        .await
    }
}
async fn drain(worker: &Runtime<Sandbox>) {
    for _ in 0..48 {
        if !worker.tick().await.unwrap() {
            return;
        }
    }
    panic!("target failed to quiesce")
}

async fn binding(owner: &PgPool, task: &Value) -> Value {
    sqlx::query_scalar(
        "SELECT release_pin FROM irminsul.workflow_runs WHERE task_id=$1 AND run_id::text=$2",
    )
    .bind(task["task_id"].as_str().unwrap())
    .bind(task["upstream_id"].as_str().unwrap())
    .fetch_one(owner)
    .await
    .unwrap()
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn w04_c_loop_return_restart_replay_and_cancel_on_draining_route(owner: PgPool) {
    let h = Lab::new(&owner).await;
    member(&owner).await;
    let worker = h.target_worker().await;
    let client = Client::new(&worker, USER);
    client.request(AGENTS, None, 403).await;
    let a = h.publish(GUIDE, 1).await;
    let b = h.publish(GUIDE, 2).await;
    assert_eq!(
        client.request(AGENTS, None, 200).await["data"][0]["name"],
        "workflow-assistant"
    );
    let old = client.submit("run-old", "private-portal-brief", 202).await;
    assert!(!h.worker.tick().await.unwrap());
    for _ in 0..5 {
        assert!(worker.tick().await.unwrap())
    }
    let path = format!("{TASKS}/{}", old["task_id"].as_str().unwrap());
    assert_eq!(client.request(&path, None, 200).await["state"], "working");
    let stop = client.submit("cancel-old", "stop", 202).await;
    let c = h.rollback(&a, &b).await;
    // A signer could have resolved B just before the cutover. B is valid
    // for control and exact replay but no longer for a first delivery.
    let stale: contracts::rollout::ReleasePin = serde_json::from_value(b.clone()).unwrap();
    let mut worker_db =
        storage::workflows::Store::begin(&h.worker_pool, &actor("workflow-runtime"))
            .await
            .unwrap();
    let request = storage::workflows::Admission {
        version: stale.version_id,
        subject: USER,
        task: "stale-task",
        message: "stale-message",
        input: json!({"brief":"late"}),
        seconds: 120,
        expires_at: expiry(),
        entry: "start",
    };
    assert!(matches!(
        worker_db
            .admit_bound(request, Some((&stale, &target())))
            .await,
        Err(Error::Conflict)
    ));
    worker_db.commit().await.unwrap();
    drop(client);
    drop(worker);
    let worker = h.target_worker().await;
    let client = Client::new(&worker, USER);
    assert_eq!(
        client.submit("run-old", "private-portal-brief", 202).await,
        old
    );
    client.submit("run-old", "different", 409).await;
    let cancel = format!("{TASKS}/{}/cancel", stop["task_id"].as_str().unwrap());
    let other = Client::new(&worker, &key(988).to_string());
    other.request(&path, None, 404).await;
    other
        .request(&cancel, Some(("cancel", json!({}))), 404)
        .await;
    assert_eq!(
        client
            .request(&cancel, Some(("cancel", json!({}))), 200)
            .await["state"],
        "canceled"
    );
    let new = client.submit("after", "new brief", 202).await;
    drain(&worker).await;
    assert_eq!(
        client.request(&path, None, 200).await["answer"],
        "Recovery guide 3"
    );
    assert_eq!(binding(&owner, &old).await, b);
    assert_eq!(binding(&owner, &stop).await, b);
    assert_eq!(binding(&owner, &new).await, c);
    let counts:(i64,i64,i64)=sqlx::query_as("SELECT count(*),count(*) FILTER (WHERE state='succeeded'),
        count(*) FILTER (WHERE state='cancelled') FROM irminsul.workflow_runs WHERE release_id IS NOT NULL")
        .fetch_one(&owner).await.unwrap();
    assert_eq!(counts, (3, 2, 1));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn w04_c_scoped_specialist_receipts_and_revocation(owner: PgPool) {
    let h = Lab::new(&owner).await;
    sqlx::query("INSERT INTO irminsul.project_roles VALUES('demo','review','publisher','workflow_delegate')").execute(&owner).await.unwrap();
    let pin = h.publish(PR, 1).await;
    member(&owner).await;
    let worker = h.target_worker().await;
    let client = Client::new(&worker, USER);
    client.request(AGENTS, None, 403).await;
    sqlx::query(
        "INSERT INTO irminsul.project_roles VALUES ('demo','review',$1,'workflow_delegate')",
    )
    .bind(USER)
    .execute(&owner)
    .await
    .unwrap();
    client.submit("invalid", "123 extra", 400).await;
    let task = client.submit("first", "123", 202).await;
    drain(&worker).await;
    let path = format!("{TASKS}/{}", task["task_id"].as_str().unwrap());
    assert_eq!(
        client.request(&path, None, 200).await["answer"],
        "Specialist reviewed PR 123. Check retry safety before merge."
    );
    assert_eq!(binding(&owner, &task).await, pin);
    let gateways:Vec<String>=sqlx::query_scalar("SELECT a.gateway FROM irminsul.workflow_attempts a
        JOIN irminsul.workflow_runs r USING(tenant_id,project_id,run_id)
        JOIN irminsul.audit_events e ON e.run_id=r.run_id::text AND e.task_id=r.task_id
        JOIN irminsul.outbox o ON o.event_id=e.event_id
        WHERE r.release_id IS NOT NULL AND e.workflow->'release'=r.release_pin
          AND e.workflow->>'attemptId'=a.attempt_id::text AND e.workflow->>'gatewayReceipt'=a.receipt::text
          AND (a.gateway<>'agent' OR EXISTS (SELECT FROM irminsul.workflow_specialist_receipts s
              WHERE s.child_task=a.child_task AND s.runtime_task=a.receipt))
        ORDER BY a.revision").fetch_all(&owner).await.unwrap();
    assert_eq!(gateways, ["mcp", "llm", "agent"]);
    client.submit("second", "123", 202).await;
    sqlx::query(
        "DELETE FROM irminsul.project_roles WHERE actor_id=$1 AND role='workflow_delegate'",
    )
    .bind(USER)
    .execute(&owner)
    .await
    .unwrap();
    client.request(&path, None, 403).await;
    drain(&worker).await;
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT state FROM irminsul.workflow_runs WHERE message_id='second'"
        )
        .fetch_one(&owner)
        .await
        .unwrap(),
        "failed"
    );
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn w04_c_require_current_user_target_and_release_proof(owner: PgPool) {
    let h = Lab::new(&owner).await;
    let pin = h.publish(GUIDE, 1).await;
    let worker = h.target_worker().await;
    let client = Client::new(&worker, USER);
    client.request(AGENTS, None, 403).await;
    member(&owner).await;
    client.request(AGENTS, None, 200).await;
    let mut wrong = Client::new(&worker, USER);
    wrong.token = token();
    wrong.request(AGENTS, None, 403).await;
    let expired = token();
    let stale = Client {
        router: worker
            .clone()
            .portal_fixture(USER.parse().unwrap(), expired.clone(), 1)
            .unwrap(),
        token: expired,
    };
    stale.request(AGENTS, None, 403).await;
    client
        .request(
            TASKS,
            Some((
                "wrong",
                json!({"agent_id":"workflow-assistant","input":{
        "messageId":"different","role":"ROLE_USER","parts":[{"text":"test"}]}}),
            )),
            400,
        )
        .await;
    let moved = Arc::new(
        Runtime::new(
            h.worker_pool.clone(),
            Arc::new(Sandbox::new(h.worker_pool.clone())),
        )
        .await
        .unwrap()
        .published("127.0.0.1:8391".parse().unwrap())
        .unwrap(),
    );
    Client::new(&moved, USER).request(AGENTS, None, 403).await;
    sqlx::query("UPDATE irminsul.portal_memberships SET active=false")
        .execute(&owner)
        .await
        .unwrap();
    client.request(AGENTS, None, 403).await;
    sqlx::query("UPDATE irminsul.portal_memberships SET active=true")
        .execute(&owner)
        .await
        .unwrap();
    sqlx::query("DELETE FROM irminsul.connection_grants WHERE actor_id=$1")
        .bind(USER)
        .execute(&owner)
        .await
        .unwrap();
    client.request(AGENTS, None, 403).await;
    sqlx::query("INSERT INTO irminsul.connection_grants VALUES ('demo','review',$1,'00000000-0000-0000-0000-000000000003')")
        .bind(USER).execute(&owner).await.unwrap();
    let row: (Value, Value) = sqlx::query_as(
        "SELECT receipts,smoke_receipt FROM irminsul.workflow_publications WHERE state='active'",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    for (nodes, smoke) in [
        (json!([row.0[0]]), row.1.clone()),
        (row.0.clone(), json!({})),
    ] {
        sqlx::query("UPDATE irminsul.workflow_publications SET receipts=$1,smoke_receipt=$2")
            .bind(nodes)
            .bind(smoke)
            .execute(&owner)
            .await
            .unwrap();
        client.request(AGENTS, None, 403).await;
    }
    sqlx::query("UPDATE irminsul.workflow_publications SET receipts=$1,smoke_receipt=$2")
        .bind(row.0)
        .bind(row.1)
        .execute(&owner)
        .await
        .unwrap();
    let task = client.submit("ok", "visible", 202).await;
    assert_eq!(binding(&owner, &task).await, pin);
    assert!(
        sqlx::query("UPDATE irminsul.workflow_runs SET release_pin=NULL")
            .execute(&h.worker_pool)
            .await
            .is_err()
    );
    let mut tx = h.worker_pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('irminsul.actor','workflow-runtime',true), set_config('irminsul.tenant','demo',true),
        set_config('irminsul.project','review',true)").execute(&mut *tx).await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM irminsul.workflow_publications")
            .fetch_one(&mut *tx)
            .await
            .unwrap(),
        0
    );
    tx.commit().await.unwrap();
    sqlx::query(
        "DELETE FROM irminsul.project_roles WHERE actor_id='publisher' AND role='publisher'",
    )
    .execute(&owner)
    .await
    .unwrap();
    client.request(AGENTS, None, 403).await;
    assert!(worker.tick().await.unwrap());
    assert_eq!(
        sqlx::query_as::<_, (String, i32)>(
            "SELECT state,attempts FROM irminsul.workflow_runs WHERE release_id IS NOT NULL"
        )
        .fetch_one(&owner)
        .await
        .unwrap(),
        ("failed".into(), 0)
    );
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
#[ignore = "requires built sites, API and Chrome"]
async fn studio_browser_workflow_portal_rollback(owner: PgPool) {
    use std::process::Stdio;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        process::Command,
    };
    let h = Lab::new(&owner).await;
    member(&owner).await;
    let a = h.publish(GUIDE, 1).await;
    let b = h.publish(GUIDE, 2).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let opts = owner.connect_options();
    let url = format!(
        "postgres://irminsul_portal:{}@{}:{}/{}",
        std::env::var("IRMINSUL_PORTAL_PASSWORD").unwrap(),
        opts.get_host(),
        opts.get_port(),
        opts.get_database().unwrap()
    );
    let config = json!({"address":listener.local_addr().unwrap(),
        "grants":[{"tenant":"demo","project":"review","subject":USER,"token":token(),
        "expiresAt":expiry(),"submit":true,"manage":true}]});
    let settings: workflow_runtime::portal::Settings =
        serde_json::from_value(config.clone()).unwrap();
    let router = settings.router(h.target_worker().await).unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut browser = Command::new("node");
    let mut child = browser
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .args(["tests/e2e/oidc/v17.mjs", "target/debug/api", "w04"])
        .env_clear()
        .envs(
            ["HOME", "LANG", "PATH"]
                .into_iter()
                .filter_map(|k| std::env::var_os(k).map(|v| (k, v))),
        )
        .env("IRMINSUL_PORTAL_DATABASE_URL", url)
        .env("W04_GATEWAY", config.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut input = child.stdin.take().unwrap();
    tokio::time::timeout(Duration::from_secs(100),async {
        assert_eq!(lines.next_line().await.unwrap().as_deref(),Some("submitted"));
        let worker=h.target_worker().await;
        for _ in 0..5{assert!(worker.tick().await.unwrap())}
        let run:Uuid=sqlx::query_scalar("SELECT r.run_id FROM irminsul.workflow_runs r
            JOIN irminsul.workflow_steps s USING(tenant_id,project_id,run_id,visit_id)
            WHERE r.release_pin=$1 AND r.state='ready' AND s.node='writer' AND s.iteration=2")
            .bind(&b).fetch_one(&owner).await.unwrap();
        let restored=h.rollback(&a,&b).await;
        drop(worker);
        input.write_all(b"rolled back\n").await.unwrap();
        assert_eq!(lines.next_line().await.unwrap().as_deref(),Some("canceled"));
        drain(h.target_worker().await.as_ref()).await;
        input.write_all(b"resumed\n").await.unwrap();
        drop(input);
        assert!(child.wait().await.unwrap().success());
        server.abort();
        h.worker_pool.close().await;
        let tasks:Vec<(String,Value)>=sqlx::query_as(
            "SELECT p.observed,r.release_pin FROM irminsul.portal_tasks p JOIN irminsul.workflow_runs r
             ON r.task_id=p.platform_task_id AND r.subject=p.subject_id::text
             WHERE r.subject=$1 AND EXISTS (SELECT FROM irminsul.audit_events e JOIN irminsul.outbox o
                USING(tenant_id,project_id,event_id) WHERE e.actor_id=r.subject AND e.operation_id=p.ref::text
                AND e.task_id=r.task_id AND e.service='portal') ORDER BY p.submitted_at")
            .bind(USER).fetch_all(&owner).await.unwrap();
        assert_eq!(tasks,vec![("completed".into(),b),("canceled".into(),restored)]);
        // Follow the journal by immutable visit ID, including both returns
        // and each read-only gateway receipt across the worker restart.
        type Visit=(Uuid,Option<Uuid>,String,Option<String>,Uuid,Option<Uuid>);
        let trace:Vec<Visit>=sqlx::query_as(
            "SELECT t.visit_id,t.next_visit,s.node,t.rule,a.worker,a.receipt
             FROM irminsul.workflow_transitions t JOIN irminsul.workflow_steps s USING(tenant_id,project_id,run_id,visit_id)
             JOIN irminsul.workflow_runs r USING(tenant_id,project_id,run_id)
             JOIN irminsul.workflow_attempts a ON a.run_id=r.run_id AND a.visit_id=s.visit_id
             JOIN irminsul.audit_events e ON e.run_id=r.run_id::text AND e.task_id=r.task_id
             JOIN irminsul.outbox o ON o.event_id=e.event_id
             WHERE r.run_id=$1 AND e.event_type='workflow_transition' AND e.workflow->>'trigger'='portal'
             AND e.workflow->'release'=r.release_pin AND e.release_id=r.release_id::text
             AND e.delegated_subject=r.subject AND e.environment='target-fixture'
             AND e.workflow->>'visit'=s.visit_id::text AND e.workflow->>'attemptId'=a.attempt_id::text
             AND e.workflow->>'gatewayReceipt' IS NOT DISTINCT FROM a.receipt::text
             AND e.workflow->>'nextVisit' IS NOT DISTINCT FROM t.next_visit::text
             AND e.workflow::text NOT LIKE '%復原步驟%' AND e.workflow::text NOT LIKE '%Recovery guide%'
             ORDER BY t.revision").bind(run).fetch_all(&owner).await.unwrap();
        assert_eq!(trace.iter().map(|r|r.2.as_str()).collect::<Vec<_>>(),
            ["start","research","writer","review","route","writer","review","route","writer","review","route","done"]);
        assert!(trace.windows(2).all(|pair|pair[0].1==Some(pair[1].0)));
        assert!(trace.last().unwrap().1.is_none());
        assert_eq!(trace.iter().filter_map(|r|r.3.as_deref()).collect::<Vec<_>>(),["improve","improve","ready"]);
        assert_ne!(trace[4].4,trace[5].4);
        assert_eq!(trace.iter().filter(|r|r.5.is_some()).count(),7);
        println!("W04-C Portal verified two owned tasks, two returns, seven model receipts, rollback and recovery");
    }).await.unwrap();
}

fn release_api(h: &Lab, name: &str) -> Router {
    api::releases::workflow_fixture(h.app.clone(), BIND.parse().unwrap(), target())
        .layer(axum::Extension(actor(name)))
}

async fn review_request(api: &Router, path: &str, approval: Option<Value>, status: u16) -> Value {
    let req = if let Some(body) = approval {
        HttpRequest::post(path)
            .header("content-type", "application/json")
            .header("idempotency-key", key(812).to_string())
            .body(Body::from(body.to_string()))
    } else {
        HttpRequest::get(path).body(Body::empty())
    };
    let response = api.clone().oneshot(req.unwrap()).await.unwrap();
    assert_eq!(response.status(), status);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let data = to_bytes(response.into_body(), 16384).await.unwrap();
    let text = String::from_utf8_lossy(&data);
    for private in [
        "instructions",
        "writer",
        "private-test-input",
        "secret://",
        "127.0.0.1",
        "Recovery guide",
    ] {
        assert!(!text.contains(private));
    }
    serde_json::from_slice(&data).unwrap_or(Value::Null)
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn workflow_release_http_requires_current_proof_and_both_grants(owner: PgPool) {
    let h = Lab::new(&owner).await;
    let v = h.freeze(GUIDE, 1).await;
    let path = format!("/api/v1/workflow-releases/{v}");
    let router = release_api(&h, "publisher");
    let anonymous = api::releases::workflow_fixture(h.app.clone(), BIND.parse().unwrap(), target());
    review_request(&anonymous, &path, None, 401).await;
    review_request(&release_api(&h, "author"), &path, None, 403).await;
    review_request(&release_api(&h, "peer"), &path, None, 403).await;
    review_request(&router, &path, None, 404).await;
    h.test(v, 10, false).await;
    let reviewed = review_request(&router, &path, None, 200).await;
    let cli = store(&h.app, &actor("publisher"))
        .review_workflow(v, &target())
        .await
        .unwrap();
    assert_eq!(reviewed["manifest"], *cli.manifest());
    assert_eq!(reviewed["reviewDigest"], cli.digest());
    let body = json!({"reviewDigest":reviewed["reviewDigest"],"expiresAt":reviewed["expiresAt"]});
    let mut forged = body.clone();
    forged["target"] = json!("other");
    review_request(&router, &path, Some(forged), 422).await;
    let mut expired = body.clone();
    expired["expiresAt"] = json!(1);
    review_request(&router, &path, Some(expired), 403).await;
    let mut stale = body.clone();
    stale["reviewDigest"] = json!("stale");
    review_request(&router, &path, Some(stale.clone()), 409).await;
    let bad = format!("{path}/rollback/{}", key(999));
    review_request(&router, &bad, None, 409).await;
    review_request(&router, &bad, Some(body.clone()), 409).await;
    let receipt = review_request(&router, &path, Some(body.clone()), 202).await;
    assert_eq!(receipt["versionId"], json!(v));
    assert_eq!(
        receipt,
        review_request(&router, &path, Some(body.clone()), 202).await
    );
    review_request(&router, &path, Some(stale), 409).await;
    sqlx::query(
        "DELETE FROM irminsul.connection_grants WHERE tenant_id='demo' AND actor_id='publisher'
        AND connection_id='00000000-0000-0000-0000-000000000001'",
    )
    .execute(&owner)
    .await
    .unwrap();
    review_request(&router, &path, None, 403).await;
    review_request(&router, &path, Some(body), 403).await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM irminsul.workflow_publications")
            .fetch_one(&owner)
            .await
            .unwrap(),
        1
    );
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
#[ignore = "requires the dashboard build and local Chromium"]
async fn studio_browser_workflow_release(owner: PgPool) {
    let h = Lab::new(&owner).await;
    let v = h.freeze(GUIDE, 1).await;
    h.test(v, 10, false).await;
    let mut source = String::new();
    let mut current = String::new();
    for revision in [1, 3] {
        let api = api::releases::fixture(
            h.app.clone(),
            BIND.parse().unwrap(),
            storage::releases::promotion::FixtureTarget::new(target().address),
        )
        .layer(axum::Extension(actor("publisher")))
        .merge(release_api(&h, "publisher"));
        let mut command = super::super::preview::studio::browser_command(api).await;
        let status = tokio::time::timeout(
            Duration::from_secs(45),
            command
                .args(["release", "workflow", &v.to_string(), &source, &current])
                .status(),
        )
        .await
        .expect("workflow release browser timed out")
        .unwrap();
        assert!(status.success());
        let jobs: Vec<(Uuid, Value)> = sqlx::query_as(
            "SELECT id,manifest FROM irminsul.workflow_publications WHERE state='queued' AND version_id=$1",
        ).bind(v).fetch_all(&owner).await.unwrap();
        assert_eq!(jobs.len(), 1);
        let (job, manifest) = &jobs[0];
        assert_eq!(h.f.attempts(Register), revision - 1);
        if revision == 1 {
            assert_eq!(manifest["action"], "promote_workflow_fixture");
            h.activate(v, *job, 1).await;
            source = job.to_string();
            current = h.publish(GUIDE, 2).await["jobId"]
                .as_str()
                .unwrap()
                .to_owned();
        } else {
            assert_eq!(manifest["action"], "rollback_workflow_fixture");
            assert_eq!(manifest["rollbackOf"]["jobId"], source);
            assert_eq!(manifest["baseline"]["jobId"], current);
            assert_eq!(
                h.verify(current.parse().unwrap()).await.unwrap()["pin"]["revision"],
                2
            );
            h.activate(v, *job, 3).await;
        }
    }
    h.app.close().await;
    h.worker_pool.close().await;
}
