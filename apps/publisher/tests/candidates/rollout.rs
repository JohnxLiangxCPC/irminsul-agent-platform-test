#[path = "preview.rs"]
mod preview;
#[path = "workflow.rs"]
mod workflow;

use super::*;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::Request as HttpRequest,
};
use mock_gateway::{Fault, Fixture, Operation::*};
use storage::releases::rollout::{Claim, Observation};
use tokio::net::TcpListener;
use tower::ServiceExt;

async fn serve(router: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    address.to_string()
}

async fn queued(owner: &PgPool) -> (PgPool, Uuid, Uuid, Fixture) {
    let (pool, v, _) = setup(owner, YAML).await;
    let who = actor("publisher");
    let s = store(&pool, &who);
    let approval = approve(&s, v, 1).await;
    let Receipt::Queued(job) = s.apply(v, queue(approval, 2)).await.unwrap() else {
        panic!()
    };
    let f = Fixture::default();
    f.observe_runtime_card(pr::fixture_card(BIND.parse().unwrap(), v));
    (pool, v, job, f)
}

async fn dispatch(pool: &PgPool, job: Uuid, address: &str) -> Result<String, ()> {
    let result = invoke(pool, BIND, &["dispatch-fixture", &job.to_string()], address).await?;
    assert_eq!(result["jobId"], job.to_string());
    Ok(result["status"].as_str().unwrap().to_owned())
}

async fn hidden(f: &Fixture, v: Uuid) {
    public_denied(f, v).await;
    assert_eq!(f.attempts(Chat) + f.attempts(CallTool), 0);
}

async fn public_listing(f: &Fixture) {
    let response = f
        .agent()
        .oneshot(
            HttpRequest::get("/api/v1/agents")
                .header("x-fixture-actor", "alice")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    let list: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(list, json!({"agents":[{"id":pr::AGENT}]}));
}

async fn public_denied(f: &Fixture, v: Uuid) {
    let before = (f.attempts(Chat), f.attempts(CallTool));
    public_listing(f).await;
    for name in [
        format!("pr-summarizer-preview-{v}"),
        "registration-1".into(),
    ] {
        let response = f
            .agent()
            .oneshot(
                HttpRequest::post("/api/v1/tasks")
                    .header("x-fixture-actor", "alice")
                    .header("content-type", "application/json")
                    .header("idempotency-key", "public-submit")
                    .body(Body::from(json!({"agent":name,"input":"test"}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(response.status().is_client_error());
    }
    assert_eq!((f.attempts(Chat), f.attempts(CallTool)), before);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn private_rollout_needs_every_ack_and_never_opens_public_access(owner: PgPool) {
    let (pool, v, job, f) = queued(&owner).await;
    let addr = serve(f.management()).await;
    hidden(&f, v).await;
    assert_eq!(dispatch(&pool, job, &addr).await.unwrap(), "pending");
    hidden(&f, v).await;
    f.report_node("registration-1", "node-a", true);
    assert_eq!(dispatch(&pool, job, &addr).await.unwrap(), "pending");
    f.report_node("registration-1", "node-b", true);
    f.inject(Status, Fault::Timeout);
    assert_eq!(dispatch(&pool, job, &addr).await.unwrap(), "pending");
    for _ in 0..2 {
        assert_eq!(dispatch(&pool, job, &addr).await.unwrap(), "preview");
    }
    hidden(&f, v).await;
    assert_eq!(
        (
            f.attempts(Register),
            f.attempts(Validate),
            f.attempts(Publish),
            f.attempts(Status)
        ),
        (1, 1, 1, 4)
    );
    let row: (String,String,String,i64,Value,String,Uuid) = sqlx::query_as(
        "SELECT j.state,d.state,j.registration_id,j.revision,j.receipts,d.definition_digest,d.version_id
         FROM irminsul.release_jobs j JOIN irminsul.deployments d ON j.deployment_id=d.id WHERE j.id=$1"
    ).bind(job).fetch_one(&owner).await.unwrap();
    assert_eq!(
        (row.0.as_str(), row.1.as_str(), row.2.as_str(), row.3, row.6),
        ("completed", "preview", "registration-1", 1, v)
    );
    assert_eq!(
        row.4,
        json!([
            {"node":"node-a","revision":1,"digest":row.5,"accepted":true},
            {"node":"node-b","revision":1,"digest":row.5,"accepted":true}
        ])
    );
    let pairs: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM (SELECT operation_id FROM irminsul.audit_events JOIN irminsul.outbox
         USING (tenant_id,project_id,event_id) WHERE release_id=$1 AND event_type LIKE 'rollout_%'
         GROUP BY operation_id HAVING count(*)=2) paired",
    )
    .bind(job.to_string())
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(pairs, 7);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn lost_write_replies_only_trigger_readback(owner: PgPool) {
    let (pool, v, job, f) = queued(&owner).await;
    let addr = serve(f.management()).await;
    for op in [Register, Validate, Publish] {
        f.inject(op, Fault::LostReply);
        assert_eq!(dispatch(&pool, job, &addr).await.unwrap(), "unknown");
        assert_eq!(f.attempts(op), 1);
    }
    assert_eq!(dispatch(&pool, job, &addr).await.unwrap(), "pending");
    assert_eq!(f.attempts(LookupRegistration), 1);
    assert_eq!(
        (
            f.attempts(Register),
            f.attempts(Validate),
            f.attempts(Publish)
        ),
        (1, 1, 1)
    );
    hidden(&f, v).await;
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn nack_permanently_blocks_even_with_a_later_positive_report(owner: PgPool) {
    let (pool, v, job, f) = queued(&owner).await;
    let addr = serve(f.management()).await;
    assert_eq!(dispatch(&pool, job, &addr).await.unwrap(), "pending");
    f.report_node("registration-1", "node-a", false);
    assert_eq!(dispatch(&pool, job, &addr).await.unwrap(), "blocked");
    f.report_node("registration-1", "node-b", true);
    assert_eq!(dispatch(&pool, job, &addr).await.unwrap(), "blocked");
    assert_eq!(f.attempts(Status), 2);
    let result: (String, bool) = sqlx::query_as(
        "SELECT d.state,(j.receipts->0->>'accepted')::bool
        FROM irminsul.deployments d JOIN irminsul.release_jobs j ON d.id=j.deployment_id",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(result, ("blocked".into(), false));
    hidden(&f, v).await;
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn wrong_gateway_card_stops_before_private_publish(owner: PgPool) {
    let (pool, v, job, f) = queued(&owner).await;
    f.observe_runtime_card(pr::fixture_card("127.0.0.1:8301".parse().unwrap(), v));
    let addr = serve(f.management()).await;
    assert_eq!(dispatch(&pool, job, &addr).await.unwrap(), "blocked");
    assert_eq!(f.attempts(Validate), 1);
    assert_eq!(f.attempts(Publish), 0);
    hidden(&f, v).await;
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn abandoned_intent_is_fenced_and_only_looked_up(owner: PgPool) {
    let (pool, _, job, f) = queued(&owner).await;
    let who = actor("publisher");
    let s = store(&pool, &who);
    let Claim::Send(old) = s.claim_rollout(job).await.unwrap() else {
        panic!()
    };
    let addr = serve(f.management()).await;
    assert!(dispatch(&pool, job, &addr).await.is_err());
    sqlx::query("UPDATE irminsul.release_jobs SET lease_until=now()-interval '1 minute'")
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(dispatch(&pool, job, &addr).await.unwrap(), "unknown");
    assert!(matches!(
        s.record_rollout(*old, Observation::Rejected).await,
        Err(Error::Conflict)
    ));
    assert_eq!(f.attempts(Register), 0);
    assert_eq!(f.attempts(LookupRegistration), 1);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn missing_intent_or_revoked_grant_prevents_dispatch(owner: PgPool) {
    let (pool, _, job, f) = queued(&owner).await;
    let addr = serve(f.management()).await;
    assert!(dispatch(&pool, job, "0.0.0.0:8300").await.is_err());
    assert!(
        invoke(
            &pool,
            "127.0.0.1:8301",
            &["dispatch-fixture", &job.to_string()],
            &addr
        )
        .await
        .is_err()
    );
    sqlx::query("REVOKE INSERT ON irminsul.outbox FROM irminsul_app")
        .execute(&owner)
        .await
        .unwrap();
    assert!(dispatch(&pool, job, &addr).await.is_err());
    let state: String = sqlx::query_scalar("SELECT state FROM irminsul.release_jobs")
        .fetch_one(&owner)
        .await
        .unwrap();
    assert_eq!(state, "queued");
    sqlx::raw_sql(
        "GRANT INSERT (tenant_id,project_id,event_id) ON irminsul.outbox TO irminsul_app;
        DELETE FROM irminsul.connection_grants WHERE actor_id='publisher'",
    )
    .execute(&owner)
    .await
    .unwrap();
    assert!(dispatch(&pool, job, &addr).await.is_err());
    assert_eq!(f.attempts(Register), 0);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn matching_nodes_for_a_different_revision_cannot_replace_the_pin(owner: PgPool) {
    let (pool, v, job, f) = queued(&owner).await;
    let addr = serve(f.management()).await;
    assert_eq!(dispatch(&pool, job, &addr).await.unwrap(), "pending");
    f.report_node("registration-1", "node-a", true);
    f.report_node("registration-1", "node-b", true);
    let changed = f.management().layer(axum::middleware::map_response(
        |response: axum::response::Response| async move {
            let (mut parts, body) = response.into_parts();
            let mut wire: Value =
                serde_json::from_slice(&to_bytes(body, 4096).await.unwrap()).unwrap();
            wire["revision"] = json!(2);
            for node in wire["nodes"].as_array_mut().unwrap() {
                node["revision"] = json!(2);
            }
            parts.headers.remove("content-length");
            axum::response::Response::from_parts(parts, Body::from(wire.to_string()))
        },
    ));
    assert_eq!(
        dispatch(&pool, job, &serve(changed).await).await.unwrap(),
        "blocked"
    );
    let pinned: i64 = sqlx::query_scalar("SELECT revision FROM irminsul.release_jobs")
        .fetch_one(&owner)
        .await
        .unwrap();
    assert_eq!(pinned, 1);
    hidden(&f, v).await;
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn committed_intent_survives_result_outage_without_a_second_write(owner: PgPool) {
    let (pool, _, job, f) = queued(&owner).await;
    let db = owner.clone();
    let observed=f.management().layer(axum::middleware::from_fn(
        move |req:axum::extract::Request,next:axum::middleware::Next|{
            let db=db.clone();
            async move {
                let intents:i64=sqlx::query_scalar(
                    "SELECT count(*) FROM irminsul.audit_events e JOIN irminsul.outbox USING(tenant_id,project_id,event_id)
                     JOIN irminsul.release_jobs j ON j.attempt_id=e.event_id
                     WHERE j.state='running' AND j.id=$1 AND e.event_type='rollout_intent'"
                ).bind(job).fetch_one(&db).await.unwrap();
                assert_eq!(intents,1);
                let response=next.run(req).await;
                sqlx::query("REVOKE INSERT ON irminsul.outbox FROM irminsul_app").execute(&db).await.unwrap();
                response
            }
        }));
    assert!(dispatch(&pool, job, &serve(observed).await).await.is_err());
    assert_eq!(f.attempts(Register), 1);
    assert_eq!(f.attempts(Validate), 0);
    let row: (String, Option<String>) =
        sqlx::query_as("SELECT state,registration_id FROM irminsul.release_jobs")
            .fetch_one(&owner)
            .await
            .unwrap();
    assert_eq!(row, ("running".into(), None));
    sqlx::raw_sql(
        "GRANT INSERT (tenant_id,project_id,event_id) ON irminsul.outbox TO irminsul_app;
        UPDATE irminsul.release_jobs SET lease_until=now()-interval '1 minute'",
    )
    .execute(&owner)
    .await
    .unwrap();
    assert_eq!(
        dispatch(&pool, job, &serve(f.management()).await)
            .await
            .unwrap(),
        "pending"
    );
    assert_eq!(
        (f.attempts(Register), f.attempts(LookupRegistration)),
        (1, 1)
    );
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn application_cannot_promote_publicly_or_skip_node_evidence(owner: PgPool) {
    let (pool, _, _, _) = queued(&owner).await;
    for sql in [
        "UPDATE irminsul.deployments SET state='active'",
        "UPDATE irminsul.deployments SET state='preview'",
        "UPDATE irminsul.release_jobs SET state='completed',phase='status',registration_id='r',
         revision=1,receipts='[{},{}]'",
    ] {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SELECT set_config('irminsul.tenant','demo',true),
            set_config('irminsul.project','review',true),set_config('irminsul.actor','publisher',true)")
            .execute(&mut *tx).await.unwrap();
        let err = sqlx::query(sql).execute(&mut *tx).await.unwrap_err();
        assert_eq!(
            err.as_database_error().unwrap().code().as_deref(),
            Some("42501")
        );
        tx.rollback().await.unwrap();
    }
}
