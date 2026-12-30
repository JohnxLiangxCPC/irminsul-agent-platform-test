use super::*;

pub(super) async fn get(app: Router, id: &str) -> (u16, Value) {
    let response = app
        .oneshot(
            HttpRequest::get(format!("/api/v1/runs/{id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    let code = response.status().as_u16();
    let body = to_bytes(response.into_body(), 32768).await.unwrap();
    let text = String::from_utf8_lossy(&body);
    for banned in [
        PR,
        "registration-",
        "review-private",
        "inputSchema",
        "arguments",
        "runtimeTaskId",
        "github__merge_pr",
        "secret://",
        "message-task-",
    ] {
        assert!(!text.contains(banned));
    }
    if code != 200 {
        assert!(body.is_empty());
    }
    (code, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

async fn start(owner: &PgPool) -> (Test, Router, Uuid) {
    let t = Test::new(owner).await;
    t.ready().await;
    let (id, _) = t.open().await;
    assert_eq!(t.submit(id, 101).await.0, 202);
    let api = t.studio(actor("alice"));
    (t, api, id)
}

pub(super) async fn execute(t: &Test, success: bool) {
    let outcome = Runtime {
        pool: t.pool.clone(),
        security: |_| {},
    }
    .run_fixture(key(105), Wire::Worker(t.f.clone()), &Policy::default())
    .await
    .unwrap()
    .unwrap();
    assert_eq!(outcome.is_ok(), success);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn owner_sees_pinned_gateway_answer_and_bounded_correlated_activity(owner: PgPool) {
    let (t, api, _) = start(&owner).await;
    let (code, before) = get(api.clone(), "task-1").await;
    assert_eq!(code, 200);
    assert_eq!(before["status"], "submitted");
    assert!(before["answer"].is_null());
    assert_eq!(before["activity"].as_array().unwrap().len(), 1);
    assert_eq!(before["versionId"], t.version.to_string());
    let run = before["runId"].as_str().unwrap();
    assert_ne!(run, t.f.runtime_id("task-1").unwrap());
    execute(&t, true).await;
    let (code, done) = get(api.clone(), run).await;
    assert_eq!(code, 200);
    assert_eq!(done["platformTaskId"], "task-1");
    assert_eq!(done["status"], "completed");
    assert_eq!(done["chargeStatus"], "pending");
    assert_eq!(done["operationId"], before["operationId"]);
    assert_eq!(done["definitionDigest"], before["definitionDigest"]);
    assert!(done["answer"].as_str().unwrap().contains("src/retry.rs"));
    let activity = done["activity"].as_array().unwrap();
    assert_eq!(activity.len(), 8);
    assert_eq!(activity[3]["kind"], "read_intent");
    for index in [1, 3, 5] {
        assert_eq!(activity[index]["reasonCode"], "authorized");
        assert_eq!(
            activity[index]["operationId"],
            activity[index + 1]["operationId"]
        );
        assert_ne!(activity[index]["eventId"], activity[index + 1]["eventId"]);
        assert_eq!(activity[index + 1]["outcome"], "completed");
    }
    assert_eq!(get(api.clone(), "task-1").await.1, done);
    assert_eq!(
        post(api.clone(), "/api/v1/runs/task-1/cancel", 106, None)
            .await
            .0,
        202
    );
    assert_eq!(t.f.attempts(CancelTask), 0);
    assert_eq!(get(api, "task-1").await.1, done);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn refused_tool_has_a_reason_and_no_read_or_answer(owner: PgPool) {
    let (t, api, _) = start(&owner).await;
    t.f.request_merge();
    execute(&t, false).await;
    let (code, report) = get(api, "task-1").await;
    assert_eq!(code, 200);
    assert_eq!(report["status"], "failed");
    assert!(report["answer"].is_null());
    let events = report["activity"].as_array().unwrap();
    assert_eq!(events.last().unwrap()["reasonCode"], "tool_denied");
    assert!(events.iter().all(|e| e["kind"] != "read_intent"));
    assert_eq!(t.f.attempts(CallTool), 0);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn cancel_reconciles_lost_reply_and_rejects_changed_task(owner: PgPool) {
    let (t, api, id) = start(&owner).await;
    let path = "/api/v1/runs/task-1/cancel";
    assert_eq!(post(api.clone(), path, 0, None).await.0, 400);
    assert_eq!(
        post(api.clone(), path, 110, Some(json!({"actor":"alice"})))
            .await
            .0,
        400
    );
    assert_eq!(t.f.attempts(CancelTask), 0);
    t.f.inject(CancelTask, Fault::LostReply);
    assert_eq!(post(api.clone(), path, 110, None).await.0, 504);
    let result = post(api.clone(), path, 110, None).await;
    assert_eq!(result.0, 202);
    assert_eq!(result, post(api.clone(), path, 110, None).await);
    assert_eq!(get(api.clone(), "task-1").await.1["status"], "cancelled");
    assert_eq!(t.submit(id, 111).await.0, 202);
    assert_eq!(
        post(api, "/api/v1/runs/task-2/cancel", 110, None).await.0,
        409
    );
    assert_eq!(t.f.attempts(CancelTask), 1);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn cross_scope_expired_and_denied_lookups_hide_results(owner: PgPool) {
    let (t, api, _) = start(&owner).await;
    execute(&t, true).await;
    let path = "/api/v1/runs/task-1/cancel";
    let mut other = actor("alice");
    other.scope.tenant = "other".into();
    for who in [actor("bob"), other] {
        assert_eq!(get(t.studio(who.clone()), "task-1").await.0, 404);
        assert_eq!(post(t.studio(who), path, 123, None).await.0, 404);
    }
    assert_eq!(t.f.attempts(GetTask), 0);
    t.f.disable_delegation();
    assert_eq!(get(api.clone(), "task-1").await.0, 403);
    sqlx::query("UPDATE irminsul.previews SET expires_at=1")
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(get(api.clone(), "task-1").await.0, 404);
    assert_eq!(post(api, path, 123, None).await.0, 404);
    assert_eq!(t.f.attempts(GetTask), 1);
    assert_eq!(t.f.attempts(CancelTask), 0);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn reject_receipt_mismatch_and_missing_audit_before_cancel(owner: PgPool) {
    let (t, api, _) = start(&owner).await;
    let path = "/api/v1/runs/task-1/cancel";
    sqlx::query("REVOKE INSERT ON irminsul.outbox FROM irminsul_app")
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(post(api.clone(), path, 125, None).await.0, 503);
    assert_eq!(t.f.attempts(GetTask), 0);
    sqlx::query("GRANT INSERT (tenant_id,project_id,event_id) ON irminsul.outbox TO irminsul_app")
        .execute(&owner)
        .await
        .unwrap();
    sqlx::query("UPDATE irminsul.preview_tasks SET operation_id=gen_random_uuid()")
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(post(api.clone(), path, 125, None).await.0, 502);
    assert_eq!(get(api, "task-1").await.0, 502);
    assert_eq!(t.f.attempts(CancelTask), 0);
}

#[sqlx::test(migrator = "storage::MIGRATOR")]
async fn activity_policies_hide_raw_records_and_follow_connection_revocation(owner: PgPool) {
    let (t, api, _) = start(&owner).await;
    execute(&t, true).await;
    for (actor, expected) in [("bob", 0), ("alice", 8), ("alice", 0)] {
        if actor == "alice" && expected == 0 {
            sqlx::query("DELETE FROM irminsul.connection_grants WHERE actor_id='alice'")
                .execute(&owner)
                .await
                .unwrap();
        }
        let mut tx = t.pool.begin().await.unwrap();
        sqlx::query(
            "SELECT set_config('irminsul.tenant','demo',true),
                set_config('irminsul.project','review',true),set_config('irminsul.actor',$1,true)",
        )
        .bind(actor)
        .execute(&mut *tx)
        .await
        .unwrap();
        let counts: (i64, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM irminsul.preview_activity),
                    (SELECT count(*) FROM irminsul.audit_events),
                    (SELECT count(*) FROM irminsul.runtime_tasks),
                    (SELECT count(*) FROM irminsul.steps),
                    (SELECT count(*) FROM irminsul.checkpoints)",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert_eq!(counts, (expected, 0, 0, 0, 0));
        tx.commit().await.unwrap();
    }
    assert_eq!(get(api, "task-1").await.0, 403);
    assert_eq!(t.f.attempts(GetTask), 0);
}
