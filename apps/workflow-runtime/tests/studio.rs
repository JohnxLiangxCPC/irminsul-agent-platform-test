//! Exercise the same Studio routes as the browser with independent
//! application and worker logins. The owner provisions disposable roles only.
use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    http::Request,
};
use contracts::{Uuid, pr};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{sync::Arc, time::Duration};
use storage::Identity;
use tower::ServiceExt;
use workflow_runtime::{Runtime, gateway::Sandbox};

#[path = "studio/approvals.rs"]
mod approvals;
#[path = "studio/nested.rs"]
mod nested;
#[path = "studio/skills.rs"]
mod skills;
#[path = "studio/specialist.rs"]
mod specialist;
#[path = "studio/triggers.rs"]
mod triggers;

const KEY: [u8; 32] = [78; 32];
const ROOT: &str = "/api/v1/workflows";
const PR: &str = include_str!("../../../spec/fixtures/workflows/pr-risk.json");
const GUIDE: &str = include_str!("../../../spec/fixtures/workflows/revise-guide.json");

struct Harness {
    app: PgPool,
    worker_pool: PgPool,
    worker: Arc<Runtime<Sandbox>>,
}
impl Harness {
    async fn new(owner: &PgPool) -> Self {
        sqlx::raw_sql("INSERT INTO irminsul.project_roles VALUES
            ('demo','review','author','workflow_delegate'),
            ('demo','review','author','workflow_trigger'),
            ('demo','review','workflow-scheduler','scheduler'), ('demo','review','workflow-webhook','webhook'),
            ('demo','review','author','workflow_approver'),
            ('demo','review','author','author'),('demo','review','alice','author'),
            ('demo','review','workflow-runtime','workflow'),
            ('demo','review','peer','skill_reviewer'), ('demo','review','maint','skill_maintainer'),
            ('demo','review','audit','auditor');
            INSERT INTO irminsul.connections(tenant_id,project_id,slug,secret_ref)
            VALUES('demo','review','sandbox','secret://fixture');
            INSERT INTO irminsul.connection_grants SELECT tenant_id,project_id,'author',id FROM irminsul.connections;
            INSERT INTO irminsul.connection_grants SELECT tenant_id,project_id,'alice',id FROM irminsul.connections;")
            .execute(owner).await.unwrap();
        let connect = |user: &str, var: &str| {
            PgPool::connect_with(
                owner
                    .connect_options()
                    .as_ref()
                    .clone()
                    .username(user)
                    .password(&std::env::var(var).unwrap()),
            )
        };
        let app = connect("irminsul_app", "IRMINSUL_TEST_PASSWORD")
            .await
            .unwrap();
        let pool = connect("irminsul_workflow", "IRMINSUL_WORKFLOW_PASSWORD")
            .await
            .unwrap();
        Self {
            app,
            worker_pool: pool.clone(),
            worker: Arc::new(
                Runtime::new(pool.clone(), Arc::new(Sandbox::new(pool)))
                    .await
                    .unwrap(),
            ),
        }
    }
    fn router(&self, actor: &str) -> Router {
        api::agents::router(self.app.clone()).layer(Extension(Identity {
            scope: pr::fixture_catalog().scope,
            actor: actor.into(),
        }))
    }
    async fn pump(&self) {
        self.worker.studio(KEY).await.unwrap();
        self.worker.tick().await.unwrap();
    }
    async fn call(&self, method: &str, path: &str, data: Value, key: u128, revision: i64) -> Value {
        let (status, body) =
            request(self.router("author"), method, path, data, key, revision).await;
        assert_eq!(status, 200, "{method} {path}");
        body
    }
    async fn freeze(&self, name: &str, text: &str) -> Uuid {
        let doc: Value = serde_json::from_str(text).unwrap();
        let path = format!("/drafts/{name}");
        let key = if name == "pr-risk" { 1 } else { 2 };
        assert_eq!(
            self.call("POST", "/check", doc.clone(), 0, 0).await["valid"],
            true
        );
        let saved = self.call("PUT", &path, doc.clone(), key, 0).await;
        assert_eq!(self.call("PUT", &path, doc, key, 0).await, saved);
        let result = self
            .call("POST", &format!("{path}/register"), Value::Null, key, 1)
            .await;
        let id = serde_json::from_value(result["candidate"].clone()).unwrap();
        assert_eq!(
            request(
                self.router("author"),
                "POST",
                &format!("/candidates/{id}/tests"),
                json!({"input":{},"scenario":"default"}),
                10,
                0
            )
            .await
            .0,
            404
        );
        assert!(self.worker.studio(KEY).await.unwrap());
        let head = self.call("GET", &path, Value::Null, 0, 0).await;
        assert_eq!(head[0]["state"], "registered");
        id
    }
    async fn start(&self, id: Uuid, input: Value, scenario: &str, key: u128) -> String {
        let controls = json!({"input":input,"scenario":scenario});
        let path = format!("/candidates/{id}/tests");
        let task = self.call("POST", &path, controls.clone(), key, 0).await;
        assert_eq!(self.call("POST", &path, controls, key, 0).await, task);
        format!("/tests/{}", task["task_id"].as_str().unwrap())
    }
    async fn drain(&self, path: &str) -> Value {
        for _ in 0..65 {
            self.pump().await;
            let view = self.call("GET", path, Value::Null, 0, 0).await;
            if !matches!(view["phase"].as_str(), Some("working" | "queued")) {
                return view;
            }
            tokio::time::sleep(Duration::from_millis(36)).await;
        }
        panic!("preview did not finish")
    }
}
async fn request(
    app: Router,
    method: &str,
    path: &str,
    data: Value,
    key: u128,
    rev: i64,
) -> (u16, Value) {
    let request = Request::builder()
        .method(method)
        .uri(format!("{ROOT}{path}"))
        .header("content-type", "application/json")
        .header("idempotency-key", Uuid::from_u128(key).to_string())
        .header("if-match", format!("\"{rev}\""))
        .body(Body::from(data.to_string()))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), 524288).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn studio_revisions_registration_grant_loss_and_private_history(owner: PgPool) {
    let h = Harness::new(&owner).await;
    let id = h.freeze("revise-guide", GUIDE).await;
    let path = "/drafts/revise-guide";
    let mut changed: Value = serde_json::from_str(GUIDE).unwrap();
    changed["spec"]["nodes"]["writer"]["instructions"] = json!("Improve the private guide.");
    let write = |key, rev| request(h.router("author"), "PUT", path, changed.clone(), key, rev);
    assert_eq!(write(2, 0).await.0, 409);
    assert_eq!(write(3, 0).await.0, 412);
    assert_eq!(write(4, 1).await.0, 200);
    let revisions = h.call("GET", path, Value::Null, 0, 0).await;
    assert_eq!(revisions[0]["revision"], 2);
    assert!(revisions[0]["candidate"].is_null());
    assert_eq!(revisions[1]["candidate"], json!(id));
    let registered = "/drafts/revise-guide?revision=1";
    assert_eq!(
        h.call("GET", registered, Value::Null, 0, 0).await,
        json!([revisions[1]])
    );
    for (actor, query) in [
        ("alice", registered),
        ("author", "/drafts/revise-guide?revision=2"),
        ("author", "/drafts/revise-guide?revision=3"),
        ("author", "/drafts/pr-risk?revision=1"),
    ] {
        assert_eq!(
            request(h.router(actor), "GET", query, Value::Null, 0, 0).await,
            (200, json!([]))
        );
    }
    for query in [
        "revision=0",
        "revision=-1",
        "revision=1&revision=2",
        "revision=",
        "actor=alice",
    ] {
        assert_eq!(
            request(
                h.router("author"),
                "GET",
                &format!("{path}?{query}"),
                Value::Null,
                0,
                0
            )
            .await
            .0,
            400
        );
    }
    let task = h
        .start(id, json!({"brief":"keep-private"}), "default", 10)
        .await;
    let result = h.drain(&task).await;
    assert_eq!(result["phase"], "succeeded");
    assert_eq!(result["task_id"], task.strip_prefix("/tests/").unwrap());
    assert_eq!(result["workflow_name"], "revise-guide");
    assert_eq!(result["workflow_revision"], 1);
    assert_eq!(result["candidate"], json!(id));
    assert_eq!(result["activity"]["visits"].as_array().unwrap().len(), 12);
    assert_eq!(result["activity"]["result"]["draft"], "Recovery guide 3");
    assert!(!result.to_string().contains("keep-private"));
    for method in ["GET", "DELETE"] {
        assert_eq!(
            request(h.router("alice"), method, &task, Value::Null, 1, 0)
                .await
                .0,
            404
        );
    }
    assert_eq!(
        request(
            api::agents::router(h.app.clone()),
            "GET",
            &task,
            Value::Null,
            1,
            0
        )
        .await
        .0,
        401
    );
    let task = h.start(id, json!({"brief":"second"}), "stalled", 11).await;
    let result = h.drain(&task).await;
    assert_eq!(result["phase"], "review_required");
    assert_eq!(
        result["activity"]["visits"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["reason"],
        "no_improvement"
    );
    sqlx::query("DELETE FROM irminsul.connection_grants WHERE actor_id='author'")
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(
        request(h.router("author"), "GET", &task, Value::Null, 1, 0)
            .await
            .0,
        403
    );
    assert_eq!(
        request(h.router("author"), "GET", registered, Value::Null, 0, 0)
            .await
            .0,
        403
    );
    let leaked: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM irminsul.audit_events e
        LEFT JOIN irminsul.outbox o USING(tenant_id,project_id,event_id)
        WHERE o.event_id IS NULL OR to_jsonb(e)::text LIKE '%keep-private%')",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert!(!leaked)
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn studio_rejects_invalid_graph_and_surfaces_retry_or_denial(owner: PgPool) {
    let h = Harness::new(&owner).await;
    let mut doc: Value = serde_json::from_str(PR).unwrap();
    doc["spec"]["nodes"]["risk"]["input"]["diff"]["from"] = json!("missing.text");
    assert_eq!(
        h.call("POST", "/check", doc.clone(), 1, 0).await["valid"],
        false
    );
    assert_eq!(
        request(h.router("author"), "PUT", "/drafts/pr-risk", doc, 5, 0)
            .await
            .0,
        422
    );
    let id = h.freeze("pr-risk", PR).await;
    for (n, scenario, phase, reason) in [
        (1, "retry", "succeeded", "not_started"),
        (2, "invalid", "review_required", "invalid_result"),
        (3, "denied", "failed", "gateway_denied"),
    ] {
        let task = h
            .start(
                id,
                json!({"repository":"demo/review","number":123}),
                scenario,
                20 + n,
            )
            .await;
        let result = h.drain(&task).await;
        assert_eq!(result["phase"], phase);
        let visits = result["activity"]["visits"].as_array().unwrap();
        assert!(visits.iter().any(|v| v["reason"] == reason));
        if n == 1 {
            assert_eq!(visits[1]["visit"], visits[2]["visit"]);
            assert_ne!(visits[1]["attemptId"], visits[2]["attemptId"]);
        }
    }
}

/// Separate Chrome process, same Studio API, private signed gateway and durable
/// worker. The test identity is preauthenticated. V17 exercises OIDC separately.
#[sqlx::test(migrator = "storage::MIGRATOR")]
#[ignore = "requires a built Studio and Chrome"]
async fn studio_browser_workflows(owner: PgPool) {
    use axum::routing::get;
    let h = Harness::new(&owner).await;
    skills::release(&h, "1.2.0", true, 0).await;
    skills::release(&h, "1.3.0", true, 1).await;
    let mut app = h.router("author").route(
        "/api/v1/me",
        get(|| async { axum::Json(json!({"displayName":"Test","csrfToken":"fixture-only"})) }),
    );
    let dashboard = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dashboard");
    for (path, file, mime) in [
        ("/", "index.html", "text/html"),
        ("/app.js", "app.js", "text/javascript"),
        ("/app.css", "app.css", "text/css"),
    ] {
        let bytes = std::fs::read(dashboard.join("dist").join(file)).unwrap();
        app = app.route(
            path,
            get(move || async move { ([("content-type", mime)], bytes) }),
        );
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let worker = tokio::spawn(async move {
        loop {
            h.pump().await;
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
    });
    let status = tokio::time::timeout(
        Duration::from_secs(150),
        tokio::process::Command::new("node")
            .current_dir(dashboard)
            .env_clear()
            .envs(
                ["HOME", "PATH", "LANG", "STUDIO_SCREENSHOTS"]
                    .into_iter()
                    .filter_map(|name| std::env::var_os(name).map(|value| (name, value))),
            )
            .args(["tests/workflows.mjs", &format!("http://{addr}")])
            .kill_on_drop(true)
            .status(),
    )
    .await
    .unwrap()
    .unwrap();
    server.abort();
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    assert!(status.success());
    let runs: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER(WHERE depth=0),
        count(*) FILTER(WHERE depth=1 AND state='succeeded' AND parent_run=root_run),
        count(*) FILTER(WHERE state='cancelled'),
        count(*) FILTER(WHERE subject <> 'author') FROM irminsul.workflow_runs",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(runs, (25, 1, 1, 0));
}
