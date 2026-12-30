#[path = "target.rs"]
pub(super) mod rollout;
use super::*;
use storage::releases::promotion::FixtureTarget;

const LIST: &str = "/api/v1/releases";

pub(super) fn target() -> FixtureTarget {
    FixtureTarget::new("127.0.0.1:8390".parse().unwrap())
}
pub(super) fn routes(t: &Test, who: Identity, fixture: FixtureTarget) -> Router {
    api::releases::fixture(t.pool.clone(), BIND.parse().unwrap(), fixture).layer(Extension(who))
}
pub(super) async fn grants(owner: &PgPool) {
    sqlx::raw_sql(
        "INSERT INTO irminsul.connections VALUES
          ('demo','review','00000000-0000-0000-0000-000000000003','target-fixture','secret://test/target');
         INSERT INTO irminsul.connection_grants VALUES
          ('demo','review','publisher','00000000-0000-0000-0000-000000000003'),
          ('demo','review','peer','00000000-0000-0000-0000-000000000003'),
          ('demo','review','alice','00000000-0000-0000-0000-000000000003');"
    ).execute(owner).await.unwrap();
}
pub(super) async fn tested(owner: &PgPool) -> Test {
    let t = Test::new(owner).await;
    grants(owner).await;
    t.ready().await;
    let (id, _) = t.open().await;
    assert_eq!(t.submit(id, 90).await.0, 202);
    runs::execute(&t, true).await;
    t
}
pub(super) fn comparison(t: &Test) -> String {
    format!("/api/v1/versions/{}/release-review", t.version)
}
pub(super) fn release(t: &Test) -> String {
    format!("/api/v1/versions/{}/releases", t.version)
}
pub(super) async fn get(app: &Router, path: &str, code: u16) -> Value {
    let r = app
        .clone()
        .oneshot(HttpRequest::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(r.status(), code);
    assert_eq!(r.headers()["cache-control"], "no-store");
    let bytes = to_bytes(r.into_body(), 65536).await.unwrap();
    if code != 200 {
        assert!(bytes.is_empty());
        return Value::Null;
    }
    let text = std::str::from_utf8(&bytes).unwrap();
    for forbidden in [
        "secret://",
        "127.0.0.1",
        "review-fast",
        "github__read_pr",
        "fixture-pr-read",
        "task-1",
        PR,
        "src/retry.rs",
        "registration-",
        "instructions",
    ] {
        assert!(
            !text.contains(forbidden),
            "unexpected private detail in review"
        );
    }
    serde_json::from_slice(&bytes).unwrap()
}
pub(super) fn request(review: &Value) -> Value {
    json!({"reviewDigest":review["reviewDigest"],"expiresAt":review["expiresAt"]})
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn scoped_review_and_replay_queue_one_inactive_target(owner: PgPool) {
    let t = tested(&owner).await;
    let api = routes(&t, actor("publisher"), target());
    let list = get(&api, LIST, 200).await;
    assert_eq!(list[0]["tested"], true);
    assert_eq!(list[0]["nodes"], json!(["node-a", "node-b"]));
    let review = get(&api, &comparison(&t), 200).await;
    let m = &review["manifest"];
    assert_eq!(m["eligible"], true);
    assert_eq!(m["sourcePreview"], list[0]["previewId"]);
    assert_eq!(m["definitionDigest"], list[0]["definitionDigest"]);
    assert_eq!(
        review["reviewDigest"],
        definition::content_digest(&serde_json::to_vec(m).unwrap())
    );
    let path = release(&t);
    let body = request(&review);
    let first = post(api.clone(), &path, 91, Some(body.clone())).await;
    assert_eq!(first.0, 202);
    assert_eq!(first.1["approvedBy"], "publisher");
    assert_eq!(first.1["state"], "queued");
    assert_eq!(first.1["nodes"], json!([]));
    assert_eq!(first.1["reviewDigest"], review["reviewDigest"]);
    assert_eq!(
        first,
        post(api.clone(), &path, 91, Some(body.clone())).await
    );
    let mut changed = body.clone();
    changed["expiresAt"] = json!(expiry() + 30);
    assert_eq!(post(api.clone(), &path, 91, Some(changed)).await.0, 409);
    assert_eq!(post(api.clone(), &path, 92, Some(body)).await.0, 409);
    let status = format!("{LIST}/{}", first.1["releaseId"].as_str().unwrap());
    assert_eq!(get(&api, &status, 200).await, first.1);
    assert_eq!(
        get(&api, LIST, 200).await[0]["releaseId"],
        first.1["releaseId"]
    );
    let rows:(i64,i64,i64,i64)=sqlx::query_as(
      "SELECT (SELECT count(*) FROM irminsul.deployments WHERE environment='target-fixture' AND state='pending'),
       (SELECT count(*) FROM irminsul.approvals WHERE action='promote_fixture'),
       (SELECT count(*) FROM irminsul.release_jobs WHERE action='promote_fixture'),
       count(*) FROM irminsul.audit_events JOIN irminsul.outbox USING (tenant_id,project_id,event_id)
       WHERE environment='target-fixture' AND event_type IN ('promotion_approved','promotion_queued') AND outcome='accepted'")
       .fetch_one(&owner).await.unwrap();
    assert_eq!(rows, (1, 1, 1, 2));
    sqlx::query("DELETE FROM irminsul.connection_grants WHERE actor_id='publisher' AND connection_id='00000000-0000-0000-0000-000000000003'")
        .execute(&owner).await.unwrap();
    get(&api, &status, 403).await;
    get(&api, &comparison(&t), 403).await;
    assert_eq!(post(api, &path, 91, Some(request(&review))).await.0, 403);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn approval_needs_both_receipts_completed_playground_and_publisher(owner: PgPool) {
    let t = Test::new(&owner).await;
    let api = routes(&t, actor("publisher"), target());
    get(&api, LIST, 403).await;
    grants(&owner).await;
    get(&routes(&t, actor("alice"), target()), LIST, 403).await;
    let mut foreign = actor("publisher");
    foreign.scope.tenant = "other".into();
    get(&routes(&t, foreign, target()), LIST, 403).await;
    get(&api, &comparison(&t), 409).await;
    t.ready().await;
    let review = get(&api, &comparison(&t), 200).await;
    assert_eq!(review["manifest"]["eligible"], false);
    assert_eq!(
        post(api.clone(), &release(&t), 91, Some(request(&review)))
            .await
            .0,
        409
    );
    let (id, _) = t.open().await;
    assert_eq!(t.submit(id, 90).await.0, 202);
    assert_eq!(
        get(&api, &comparison(&t), 200).await["manifest"]["eligible"],
        false
    );
    runs::execute(&t, true).await;
    assert_eq!(
        post(api.clone(), &release(&t), 91, Some(request(&review)))
            .await
            .0,
        409
    );
    sqlx::query(
        "UPDATE irminsul.release_jobs SET receipts=jsonb_set(receipts,'{0,digest}','\"changed\"')",
    )
    .execute(&owner)
    .await
    .unwrap();
    get(&api, &comparison(&t), 409).await;
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn revalidate_target_on_approval_and_require_retest_for_drift(owner: PgPool) {
    let t = tested(&owner).await;
    let who = actor("publisher");
    let api = routes(&t, who.clone(), target());
    let baseline = get(&api, &comparison(&t), 200).await;
    let mut changed = target();
    changed.address = "127.0.0.1:8391".parse().unwrap();
    let moved = routes(&t, who.clone(), changed);
    let next = get(&moved, &comparison(&t), 200).await;
    assert_eq!(next["manifest"]["eligible"], true);
    assert_ne!(next["reviewDigest"], baseline["reviewDigest"]);
    assert_eq!(
        post(moved, &release(&t), 80, Some(request(&baseline)))
            .await
            .0,
        409
    );

    for field in [
        "schema",
        "toolTarget",
        "permission",
        "toolCalling",
        "modelOutput",
        "limits",
        "runtimeImage",
    ] {
        let mut changed = target();
        match field {
            "schema" => changed.catalog.tools[0].schema_digest = Some([9; 32]),
            "toolTarget" => changed.catalog.tools[0].target_id = "new-private-route".into(),
            "permission" => changed.catalog.tools[0].effect = None,
            "toolCalling" => changed.catalog.models[0].tool_calling = false,
            "modelOutput" => changed.catalog.models[0].max_output_tokens = 2048,
            "limits" => changed.policy.limits.max_model_calls = 1,
            _ => changed.image = "different-image".into(),
        }
        let app = routes(&t, who.clone(), changed);
        let diff = get(&app, &comparison(&t), 200).await;
        assert_ne!(diff["reviewDigest"], baseline["reviewDigest"]);
        assert_eq!(diff["manifest"]["eligible"], false);
        assert!(
            diff["manifest"]["checks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["field"] == field && r["status"] == "retest")
        );
        for data in [&baseline, &diff] {
            assert_eq!(
                post(app.clone(), &release(&t), 80, Some(request(data)))
                    .await
                    .0,
                409
            );
        }
    }
    let mut forged = request(&baseline);
    forged["approvedBy"] = json!("alice");
    assert_eq!(
        post(api.clone(), &release(&t), 80, Some(forged)).await.0,
        422
    );
    for deadline in [1, expiry() + 3600] {
        let mut stale = request(&baseline);
        stale["expiresAt"] = json!(deadline);
        assert_eq!(
            post(api.clone(), &release(&t), 80, Some(stale)).await.0,
            409
        );
    }
    assert_eq!(
        post(api, &release(&t), 80, Some(request(&baseline)))
            .await
            .0,
        202
    );
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn session_history_is_never_promoted(owner: PgPool) {
    let t = sessions::sandbox(&owner).await;
    grants(&owner).await;
    let (id, _) = t.open().await;
    assert_eq!(t.submit(id, 90).await.0, 202);
    Runtime {
        pool: t.pool.clone(),
        security: |_| panic!(),
    }
    .run_session_fixture(
        key(2),
        Wire::Worker(t.f.clone()),
        &sessions::policy(),
        &storage::memory::ContentKey::new(&[8; 32]),
        sessions::approve_pair,
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    let app = routes(&t, actor("publisher"), target());
    let review = get(&app, &comparison(&t), 200).await;
    let manifest = &review["manifest"];
    assert!(manifest["testEvent"].is_string());
    assert_eq!(manifest["eligible"], false);
    assert!(manifest["checks"].as_array().unwrap().contains(&json!({
       "field":"memory","sandbox":"session","target":"disabled","status":"retest"
    })));
    assert_eq!(
        post(app, &release(&t), 91, Some(request(&review))).await.0,
        409
    );
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn outbox_failure_and_concurrent_review_leave_only_one_job(owner: PgPool) {
    let t = tested(&owner).await;
    let api = routes(&t, actor("publisher"), target());
    let body = request(&get(&api, &comparison(&t), 200).await);
    let path = release(&t);
    sqlx::query("REVOKE INSERT ON irminsul.outbox FROM irminsul_app")
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(
        post(api.clone(), &path, 93, Some(body.clone())).await.0,
        503
    );
    sqlx::query("GRANT INSERT (tenant_id,project_id,event_id) ON irminsul.outbox TO irminsul_app")
        .execute(&owner)
        .await
        .unwrap();
    let counts = async || {
        sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT (SELECT count(*) FROM irminsul.approvals WHERE action='promote_fixture'),
       (SELECT count(*) FROM irminsul.deployments WHERE environment='target-fixture'),
       (SELECT count(*) FROM irminsul.release_jobs WHERE action='promote_fixture')",
        )
        .fetch_one(&owner)
        .await
        .unwrap()
    };
    assert_eq!(counts().await, (0, 0, 0));
    let peer = api::releases::fixture(app(&owner).await, BIND.parse().unwrap(), target())
        .layer(Extension(actor("peer")));
    let (left, right) = tokio::join!(
        post(api, &path, 93, Some(body.clone())),
        post(peer, &path, 94, Some(body))
    );
    assert!(matches!((left.0, right.0), (202, 409) | (409, 202)));
    assert_eq!(counts().await, (1, 1, 1));
}
