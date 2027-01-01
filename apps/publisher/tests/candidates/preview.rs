//! Exercise the full private path. Studio receives a UserClient and has
//! neither the publisher grant nor the signing key used by the Agent Gateway.
#[path = "evaluation.rs"]
mod evaluation;
#[path = "promotion.rs"]
mod promotion;
#[path = "runs.rs"]
mod runs;
#[path = "sessions.rs"]
mod sessions;
#[path = "studio.rs"]
pub(super) mod studio;

use super::*;
use agent_runtime::Runtime;
use axum::{
    Extension,
    http::{Response, StatusCode},
};
use celestia_client::{
    Access, Audience, Error as ClientError, Gateway, Grant, Reply, TaskState, Transport, UserClient,
};
use mock_gateway::REVISION;
use ring::rand::{SecureRandom, SystemRandom};
use std::{sync::Arc, time::Duration};
use tokio::time::Instant;

const PR: &str = "Summarize PR 123.";

enum Wire {
    Studio(Router),
    Discovery(Fixture),
    Worker(Fixture),
}

impl Transport for Wire {
    async fn send(
        &self,
        grant: &Grant,
        gateway: Gateway,
        mut req: HttpRequest<Vec<u8>>,
    ) -> Result<Reply, ClientError> {
        assert!(req.uri().authority().is_none());
        assert!(req.headers().get("authorization").is_none());
        let router = match (self, grant.audience, gateway) {
            (Self::Studio(router), Audience::User, Gateway::Agent) => {
                assert!(req.uri().path().starts_with("/api/v1/tasks"));
                router.clone()
            }
            (Self::Discovery(f), Audience::User, Gateway::Llm) => {
                assert_eq!(req.uri().path(), "/v1/models");
                f.llm()
            }
            (Self::Discovery(f), Audience::User, Gateway::Mcp) => {
                assert_eq!(req.uri().path(), "/mcp/engineering");
                let rpc: Value = serde_json::from_slice(req.body()).unwrap();
                assert!(matches!(
                    rpc["method"].as_str(),
                    Some("initialize" | "tools/list")
                ));
                f.mcp()
            }
            (Self::Worker(f), Audience::Runtime, Gateway::Llm) => f.llm(),
            (Self::Worker(f), Audience::Runtime, Gateway::Mcp) => f.mcp(),
            _ => panic!("unexpected destination"),
        };
        req.headers_mut()
            .insert("x-fixture-actor", grant.access.actor.parse().unwrap());
        req.headers_mut().insert(
            "x-fixture-environment",
            grant.access.environment.parse().unwrap(),
        );
        if let Some(id) = &grant.task_id {
            req.headers_mut()
                .insert("x-fixture-task", id.parse().unwrap());
        }
        let response = router.oneshot(req.map(Body::from)).await.unwrap();
        let (parts, body) = response.into_parts();
        assert_eq!(parts.headers["x-fixture-revision"], REVISION);
        Ok(Reply {
            revision: REVISION.into(),
            response: Response::from_parts(parts, to_bytes(body, 262144).await.unwrap().to_vec()),
        })
    }
}

struct Test {
    pool: PgPool,
    f: Fixture,
    version: Uuid,
    job: Uuid,
    gateway: Router,
    runtime: Router,
    admin: String,
}

impl Test {
    async fn new(owner: &PgPool) -> Self {
        let (pool, version, job, f) = queued(owner).await;
        Self::grant_access(owner).await;
        Self::bind(pool, version, job, f).await
    }

    async fn grant_access(owner: &PgPool) {
        sqlx::raw_sql(
            "INSERT INTO irminsul.project_roles VALUES
            ('demo','review','agent-runtime','runtime'),('demo','review','alice','author'),
            ('demo','review','bob','author'),('other','review','alice','author');
            INSERT INTO irminsul.connection_grants VALUES
            ('demo','review','alice','00000000-0000-0000-0000-000000000001'),
            ('demo','review','bob','00000000-0000-0000-0000-000000000001'),
            ('other','review','alice','00000000-0000-0000-0000-000000000002');",
        )
        .execute(owner)
        .await
        .unwrap();
    }

    async fn bind(pool: PgPool, version: Uuid, job: Uuid, f: Fixture) -> Self {
        let mut secret = [0; 32];
        SystemRandom::new().fill(&mut secret).unwrap();
        let runtime = a2a::fixture(
            BIND.parse().unwrap(),
            version,
            secret,
            Runtime {
                pool: pool.clone(),
                security: |_| {},
            },
        );
        let card = runtime
            .clone()
            .oneshot(
                HttpRequest::get("/.well-known/agent-card.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(card.status(), 200);
        f.observe_runtime_card(
            serde_json::from_slice(&to_bytes(card.into_body(), 4096).await.unwrap()).unwrap(),
        );
        let gateway = f.preview_agent(runtime.clone(), version.to_string(), secret);
        let admin = serve(f.management()).await;
        Self {
            pool,
            f,
            version,
            job,
            gateway,
            runtime,
            admin,
        }
    }

    async fn ready(&self) {
        assert_eq!(
            dispatch(&self.pool, self.job, &self.admin).await.unwrap(),
            "pending"
        );
        for node in contracts::rollout::NODES {
            self.f.report_node("registration-1", node, true);
        }
        assert_eq!(
            dispatch(&self.pool, self.job, &self.admin).await.unwrap(),
            "preview"
        );
    }

    fn grant(who: &Identity) -> Grant {
        Grant {
            access: Access {
                scope: who.scope.clone(),
                actor: who.actor.clone(),
                environment: "sandbox".into(),
                connection_ref: "sandbox".into(),
                revision: REVISION.into(),
            },
            audience: Audience::User,
            task_id: None,
            expires_at: Instant::now() + Duration::from_secs(60),
        }
    }

    fn client(&self, who: &Identity) -> UserClient<Wire> {
        UserClient::fixture(Self::grant(who), Wire::Studio(self.gateway.clone())).unwrap()
    }

    fn studio(&self, who: Identity) -> Router {
        api::previews::router::<Wire>(self.pool.clone())
            .layer(Extension(Arc::new(self.client(&who))))
            .layer(Extension(who))
    }

    async fn open(&self) -> (Uuid, Value) {
        let path = format!("/api/v1/versions/{}/previews", self.version);
        let (code, handle) = post(self.studio(actor("alice")), &path, 20, None).await;
        assert_eq!(code, 202);
        assert_eq!(handle["jobId"], self.job.to_string());
        assert_eq!(handle["versionId"], self.version.to_string());
        assert_eq!(
            post(self.studio(actor("alice")), &path, 20, None).await.1,
            handle
        );
        (
            Uuid::parse_str(handle["previewId"].as_str().unwrap()).unwrap(),
            handle,
        )
    }

    async fn submit(&self, id: Uuid, n: u128) -> (u16, Value) {
        post(
            self.studio(actor("alice")),
            &format!("/api/v1/previews/{id}/tasks"),
            n,
            Some(json!({"input":PR})),
        )
        .await
    }
}

async fn post(router: Router, path: &str, n: u128, body: Option<Value>) -> (u16, Value) {
    let request = HttpRequest::post(path)
        .header("content-type", "application/json")
        .header("idempotency-key", key(n).to_string())
        .header("x-fixture-actor", "alice")
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    let code = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);
    for hidden in [
        "registration-",
        "secret://",
        "127.0.0.1",
        "Fixture-HMAC",
        PR,
        "review-fast",
    ] {
        assert!(!text.contains(hidden));
    }
    (code, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn authorized_preview_runs_the_pinned_version_only_through_the_gateway(owner: PgPool) {
    let t = Test::new(&owner).await;
    let (id, handle) = t.open().await;
    assert_eq!(t.submit(id, 21).await.0, 409);
    assert_eq!(t.f.attempts(SubmitTask), 0);
    t.ready().await;
    let (code, receipt) = t.submit(id, 21).await;
    assert_eq!(code, 202);
    assert_eq!(
        receipt,
        json!({"platformTaskId":"task-1","versionId":t.version,"previewId":id,"definitionDigest":handle["definitionDigest"]})
    );
    assert!(t.f.runtime_id("task-1").is_some());
    let answer = Runtime {
        pool: t.pool.clone(),
        security: |_| {},
    }
    .run_fixture(key(90), Wire::Worker(t.f.clone()), &Policy::default())
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    let final_task = t.client(&actor("alice")).task("task-1").await.unwrap();
    assert_eq!(final_task.status, TaskState::Completed);
    assert!(answer.contains("src/retry.rs"));
    assert_eq!(final_task.answer, Some(answer));
    assert_eq!((t.f.attempts(Chat), t.f.upstream_reads()), (2, 1));
    let joined: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM irminsul.preview_tasks t JOIN irminsul.previews p ON p.id=t.preview_id
         JOIN irminsul.runtime_tasks r ON r.platform_task_id=t.platform_task_id AND r.version_id=p.version_id
         JOIN irminsul.audit_events e ON e.task_id=t.platform_task_id AND e.operation_id=t.operation_id::text
         JOIN irminsul.outbox o ON o.event_id=e.event_id
         WHERE p.id=$1 AND p.definition_digest=$2 AND e.release_id=p.job_id::text AND e.outcome='accepted'"
    ).bind(id).bind(handle["definitionDigest"].as_str().unwrap()).fetch_one(&owner).await.unwrap();
    assert_eq!(joined, 1);
    public_denied(&t.f, t.version).await;
    for request in [
        HttpRequest::get("/api/v1/tasks/task-1"),
        HttpRequest::post("/api/v1/tasks/task-1/cancel"),
    ] {
        let response =
            t.f.agent()
                .oneshot(
                    request
                        .header("x-fixture-actor", "alice")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
        assert_eq!(response.status(), 404);
    }
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn preview_replay_reads_back_a_lost_reply_without_a_second_submission(owner: PgPool) {
    let t = Test::new(&owner).await;
    t.ready().await;
    let (id, _) = t.open().await;
    t.f.inject(SubmitTask, Fault::LostReply);
    assert_eq!(t.submit(id, 22).await.0, 504);
    let receipt = t.submit(id, 22).await;
    assert_eq!(receipt.0, 202);
    assert_eq!(t.submit(id, 22).await, receipt);
    let path = format!("/api/v1/previews/{id}/tasks");
    assert_eq!(
        post(
            t.studio(actor("alice")),
            &path,
            22,
            Some(json!({"input":"changed"}))
        )
        .await
        .0,
        409
    );
    assert_eq!((t.f.attempts(SubmitTask), t.f.attempts(GetTask)), (1, 2));
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM irminsul.preview_tasks),(SELECT count(*) FROM irminsul.runs)",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(counts, (1, 1));
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn expired_preview_denies_dispatch_in_both_layers(owner: PgPool) {
    let t = Test::new(&owner).await;
    t.ready().await;
    let (id, handle) = t.open().await;
    assert!(handle["expiresAt"].as_i64().unwrap() <= expiry());
    t.f.advance_ms(901000);
    assert_eq!(t.submit(id, 23).await.0, 404);
    assert_eq!(t.f.attempts(SubmitTask), 1);
    assert!(t.f.runtime_id("task-1").is_none());
    sqlx::query("UPDATE irminsul.previews SET expires_at=1")
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(t.submit(id, 24).await.0, 404);
    assert_eq!(
        post(
            t.studio(actor("alice")),
            &format!("/api/v1/versions/{}/previews", t.version),
            25,
            None
        )
        .await
        .0,
        404
    );
    assert_eq!(t.f.attempts(SubmitTask), 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM irminsul.runs")
            .fetch_one(&owner)
            .await
            .unwrap(),
        0
    );
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn unauthorized_callers_and_unsigned_runtime_posts_create_no_tasks(owner: PgPool) {
    let t = Test::new(&owner).await;
    t.ready().await;
    let (id, _) = t.open().await;
    let path = format!("/api/v1/previews/{id}/tasks");
    let input = Some(json!({"input":PR}));
    let mut foreign = actor("alice");
    foreign.scope.tenant = "other".into();
    for who in [foreign, actor("bob")] {
        assert_eq!(post(t.studio(who), &path, 31, input.clone()).await.0, 404);
    }
    let none = api::previews::router::<Wire>(t.pool.clone());
    assert_eq!(post(none, &path, 31, input.clone()).await.0, 401);
    let mismatch = api::previews::router::<Wire>(t.pool.clone())
        .layer(Extension(actor("alice")))
        .layer(Extension(Arc::new(t.client(&actor("bob")))));
    assert_eq!(post(mismatch, &path, 31, input).await.0, 403);
    assert_eq!(
        post(
            t.studio(actor("alice")),
            &path,
            32,
            Some(json!({"input":PR,"url":"https://example.invalid"}))
        )
        .await
        .0,
        422
    );
    let direct = t
        .runtime
        .clone()
        .oneshot(
            HttpRequest::post(a2a::PATH)
                .header("content-type", "application/json")
                .header("a2a-version", "1.0")
                .header("x-fixture-actor", "alice")
                .body(Body::from(json!({"input":PR}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(direct.status(), StatusCode::UNAUTHORIZED);
    sqlx::query("DELETE FROM irminsul.connection_grants WHERE actor_id='alice'")
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(t.submit(id, 33).await.0, 403);
    assert_eq!(t.f.attempts(SubmitTask), 0);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM irminsul.runtime_tasks")
            .fetch_one(&owner)
            .await
            .unwrap(),
        0
    );
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn preview_outbox_failure_denies_admission_and_preserves_retry(owner: PgPool) {
    let t = Test::new(&owner).await;
    t.ready().await;
    let (id, _) = t.open().await;
    sqlx::query("REVOKE INSERT ON irminsul.outbox FROM irminsul_app")
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(t.submit(id, 40).await.0, 503);
    assert_eq!(t.f.attempts(SubmitTask), 0);
    sqlx::query("GRANT INSERT (tenant_id,project_id,event_id) ON irminsul.outbox TO irminsul_app")
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(t.submit(id, 40).await.0, 202);
    assert_eq!(t.f.attempts(SubmitTask), 1);
    t.f.disable_delegation();
    assert_eq!(t.submit(id, 40).await.0, 403);
    assert_eq!(t.f.attempts(SubmitTask), 1);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn gateway_rejects_forged_pins_and_missing_or_conflicting_node_proof(owner: PgPool) {
    let t = Test::new(&owner).await;
    t.ready().await;
    let (id, _) = t.open().await;
    let who = actor("alice");
    let store = storage::previews::PreviewStore {
        pool: &t.pool,
        identity: &who,
    };
    let submission = store.admit(id, key(41), PR).await.unwrap();
    let pin = submission.pin;
    let client = t.client(&who);
    for n in 0..6 {
        let mut changed = pin.clone();
        match n {
            0 => changed.revision += 1,
            1 => changed.registration_id = "registration-2".into(),
            2 => changed.version_id = key(400),
            3 => changed.digest = "changed".into(),
            4 => changed.job_id = key(600),
            _ => changed.expires_at += 60,
        }
        assert_eq!(
            client.preview(&changed, "forged", Some(PR)).await,
            Err(ClientError::NotFound)
        );
    }
    t.f.report_node("registration-1", "node-a", false);
    assert_eq!(
        client.preview(&pin, "conflict", Some(PR)).await,
        Err(ClientError::NotFound)
    );
    assert!(t.f.runtime_id("task-1").is_none());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM irminsul.runtime_tasks")
            .fetch_one(&owner)
            .await
            .unwrap(),
        0
    );
}
